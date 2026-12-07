//! End-to-end tests for `fq invocation resume` (#373): the operator
//! recovery path for ambiguous invocations, exercised against a real
//! spawned daemon, a private broker, and a scripted mock LLM.
//!
//! The acceptance scenario is the one the feature exists for: an
//! invocation is SIGKILLed mid-`builtin__exec` (the WAL freezes with a
//! `dispatched` row and no `completed`), the restarted daemon
//! classifies it Ambiguous, the operator resumes it, and the
//! invocation completes under its own steam. The mock LLM doubles as
//! the oracle for the injection contract: the post-resume model
//! request must carry the synthetic interrupted-result notice — the
//! disclosure is *conversation content*, so it is asserted at the
//! wire, not inferred from logs.
//!
//! SIGKILL (not SIGTERM/SIGINT) is load-bearing: any graceful path
//! would drain or complete the dispatch and the invocation would
//! never be Ambiguous. This is the crash the recovery taxonomy's
//! third category exists for.
//!
//! Isolation follows daemon_shutdown.rs: every test spawns its own
//! nats-server (#233) and its own daemon over a scratch config, so
//! tests run in parallel with no shared broker and no locks.
//!
//! The last two tests are about admission rather than the injection
//! (#994): a resume — the operator's, and startup recovery's automatic
//! one — takes a `max_concurrent_invocations` permit like every other
//! run. They share this file for its harness. Both run at the default cap
//! of 1, and the mock LLM is the oracle again: the order it was asked in
//! is the order the runs held the one worker.
//!
//! The tests at the end are about what the next start does with an event
//! the stopped daemon's coordination consumer never folded (issue 1070):
//! a drop, or the run's own `failed`, on the stream while no daemon runs.
//! They share this file for the same harness, and their oracles are the
//! `system.recovery` count, the model's requests and `fq invocation show`.

#![cfg(unix)]

use std::process::{Command, Output, Stdio};

use fq_test_support::TestChild;
use futures::StreamExt;
use std::time::{Duration, Instant};

use fq_runtime::test_support::mock_anthropic::{MockAnthropicServer, MockResponse};
use serde_json::json;

/// The daemon is its own binary; `fq` cannot start one.
fn fqd_binary() -> &'static str {
    env!("CARGO_BIN_EXE_fqd")
}

/// Scratch layout for one test: config, agents, cache, and a
/// workspace dir the agent's sandbox permits. Unique per test run so
/// parallel tests never collide.
struct Scratch {
    root: std::path::PathBuf,
    dir: Option<tempfile::TempDir>,
    /// Held so `fq.toml` can be rewritten in full once the daemon
    /// reports the edge address it actually bound — see
    /// [`Scratch::pin_edge_bind`].
    mock_base_url: String,
}

impl Scratch {
    fn new(tag: &str, mock_base_url: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = tempfile::Builder::new()
            .prefix(&format!("fq-resume-{tag}-{}-{nanos}-", std::process::id()))
            .tempdir_in(std::env::temp_dir())
            .expect("create scratch directory");
        let root = dir.path().to_path_buf();
        std::fs::create_dir_all(root.join("cache")).unwrap();
        std::fs::create_dir_all(root.join("agents")).unwrap();
        std::fs::create_dir_all(root.join("workspace")).unwrap();
        std::fs::create_dir_all(root.join("xdg")).unwrap();

        // The agent under test: one exec tool, sandboxed to the
        // scratch workspace. The mock decides what it "asks" for; the
        // definition only has to permit it.
        std::fs::write(
            root.join("agents").join("resume-probe.md"),
            format!(
                "---\nname: resume-probe\nmodel: claude-haiku-4-5\ntools:\n  - builtin__exec\n\
                 sandbox:\n  exec_cwd:\n    - {}\nbudget: 1.00\n---\n\n\
                 Test probe agent. Run the command you are told to run.\n",
                root.join("workspace").display()
            ),
        )
        .unwrap();

        let scratch = Self {
            root,
            dir: Some(dir),
            mock_base_url: mock_base_url.to_string(),
        };

        // Port 0: the kernel picks, the daemon reports what it got, and
        // the first `Daemon::pair` writes that back here
        // (`pin_edge_bind`).
        //
        // The shape this replaces bound a socket to find a free port,
        // dropped it, and wrote the number into this file for the
        // daemon to bind seconds later. The wrong assumption is that a
        // port observed free stays free: across that gap nothing owns
        // it, so it belongs to whoever asks next. The four tests in
        // this file run in parallel and reach this constructor within
        // milliseconds of each other, and every other suite standing up
        // its own daemon, broker and mock is drawing from the same
        // ephemeral range at the same time, so two draws can return the
        // same number. It only bites under load, because only under
        // load do the starts overlap.
        //
        // What it costs is a daemon that dies on `fq_edge::bind` before
        // it ever prints `Runtime ready` (`fq-cli/src/lib.rs` — the
        // bind is fatal and precedes the banner), so the test that lost
        // the race reports "daemon exited while waiting for
        // \"Runtime ready\"" and the operator-visible reason — someone
        // else has the port — appears nowhere in it. `:0` has no gap in
        // which to lose the port, so the first start cannot race at
        // all.
        scratch.write_config("127.0.0.1:0");
        scratch
    }

    fn path(&self, rel: &str) -> std::path::PathBuf {
        self.root.join(rel)
    }

    /// Write `fq.toml` with `edge_bind` as the edge address.
    ///
    /// The pricing guarantee (#62) requires the model declared; the
    /// haiku name resolves in the LiteLLM table. `base_url` points the
    /// daemon's LLM client at this test's mock server.
    fn write_config(&self, edge_bind: &str) {
        let mock_base_url = &self.mock_base_url;
        std::fs::write(
            self.path("fq.toml"),
            format!(
                "[edge]\nbind = \"{edge_bind}\"\n\n\
                 [providers.anthropic]\nmodels = [\"claude-haiku-4-5\"]\nbase_url = \"{mock_base_url}\"\n"
            ),
        )
        .unwrap();
    }

    /// Freeze the address the first daemon actually bound, so every
    /// later start of this scratch lands on the same one.
    ///
    /// The pin itself is load-bearing and always was: these tests
    /// restart the daemon, and the client pairing has to survive the
    /// restart — same address, same persisted identity, same token.
    /// Client verbs dial `[edge] bind` out of this file while `fq
    /// connect` stores the pairing under the address it is handed, so
    /// the two have to name the same place; leaving `:0` here would
    /// hand every restart a fresh port and break the pairing under
    /// test. What was wrong before was the *timing*, not the pinning —
    /// an address chosen before anything owned it is a bet, whereas the
    /// one the daemon is already listening on is a fact.
    ///
    /// The daemon reads this file once at startup and nothing rereads
    /// it, so rewriting it under a live daemon is safe.
    fn pin_edge_bind(&self, addr: &str) {
        self.write_config(addr);
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let path = self.dir.take().expect("scratch guard present").keep();
            eprintln!("test failed; scratch preserved at {}", path.display());
        }
    }
}

/// Run an `fq` CLI verb against this test's daemon/state, returning
/// the completed output. Never panics on non-zero exit — the error
/// matrix asserts on failures deliberately.
fn run_fq(scratch: &Scratch, nats_url: &str, args: &[&str]) -> Output {
    Command::new(fq_client_binary())
        .args(args)
        .env("FQ_CLI_CONFIG", scratch.path("fq.toml"))
        .env("FQ_NATS_URL", nats_url)
        .env("FQ_CACHE_DIR", scratch.path("cache"))
        .env("FQ_STATE_DIR", scratch.path("state"))
        .env("FQ_AGENTS_DIR", scratch.path("agents"))
        .env("XDG_CONFIG_HOME", scratch.path("xdg"))
        .env("ANTHROPIC_API_KEY", "test-key-unused-by-mock")
        .output()
        .expect("run fq CLI")
}

struct Daemon {
    child: TestChild,
    log_path: std::path::PathBuf,
}

impl Daemon {
    fn spawn(scratch: &Scratch, nats_url: &str, log_name: &str) -> Self {
        let log_path = scratch.path(log_name);
        let log = std::fs::File::create(&log_path).expect("create daemon log");
        let log_err = log.try_clone().expect("clone log handle");
        let child = TestChild::builder(fqd_binary())
            .env("FQ_DAEMON_CONFIG", scratch.path("fq.toml"))
            .env("FQ_NATS_URL", nats_url)
            .env("FQ_CACHE_DIR", scratch.path("cache"))
            .env("FQ_STATE_DIR", scratch.path("state"))
            .env("FQ_AGENTS_DIR", scratch.path("agents"))
            .env("ANTHROPIC_API_KEY", "test-key-unused-by-mock")
            // JSON logs: single-line, no ANSI — the id extraction and
            // needle waits parse this, not the human format.
            .env("FQ_LOG_FORMAT", "json")
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(log_err))
            .spawn();
        Self { child, log_path }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log_path).unwrap_or_default()
    }

    /// Pair the CLI with this daemon's edge (idempotent): the flipped
    /// read verbs (`invocation list`/`show`) speak the authenticated
    /// edge, so tests that verify through them need the stored
    /// pairing. Only the FIRST daemon of a scratch mints the identity;
    /// later daemons reuse it, and the address pinned here keeps the
    /// stored pairing valid across restarts.
    ///
    /// The address comes out of the daemon log because it exists
    /// nowhere else — the kernel chose it — and is matched by content,
    /// never by line number. The token and the fingerprint come from
    /// the files the daemon wrote beside its identity (#545): the log
    /// used to carry the token, and reading it back from there was the
    /// #454 flake — a tracing line could land between the banner and
    /// the token, and a positional read handed `fq connect` a log event
    /// as a credential. (`tests/smoke/smoke.sh` reads the same values
    /// from the same places.)
    fn pair(&self, scratch: &Scratch) {
        if scratch
            .path("xdg")
            .join("factor-q/connections.toml")
            .exists()
        {
            return;
        }
        let log = self.log();
        let addr = log
            .lines()
            .find_map(|l| l.trim().strip_prefix("- edge is listening on "))
            .expect("edge addr in daemon log")
            .trim()
            .to_string();
        // First daemon of this scratch, so `fq.toml` still says `:0`.
        // Record what the kernel actually handed it before any client
        // verb — or the restarted daemon — reads `[edge] bind` back out
        // of that file.
        scratch.pin_edge_bind(&addr);
        let token = fq_test_support::admin_token(&scratch.path("state"));
        let fingerprint = fq_test_support::edge_fingerprint(&scratch.path("state"));
        let out = Command::new(fq_client_binary())
            .args([
                "connect",
                &addr,
                "--token",
                &token,
                "--fingerprint",
                &fingerprint,
            ])
            .env("FQ_CLI_CONFIG", scratch.path("fq.toml"))
            .env("XDG_CONFIG_HOME", scratch.path("xdg"))
            .stdin(std::process::Stdio::piped())
            .output()
            .expect("run fq connect");
        assert!(
            out.status.success(),
            "fq connect failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Poll the daemon log until `needle` appears. Panics (with the
    /// full log) if the daemon exits or the deadline passes first —
    /// a hung wait must fail loudly, not sit out the suite timeout.
    async fn await_log(&mut self, needle: &str, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().expect("poll daemon") {
                panic!(
                    "daemon exited ({status:?}) while waiting for {needle:?}\n--- log ---\n{}",
                    self.log()
                );
            }
            if self.log().contains(needle) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!(
            "daemon log never contained {needle:?} within {timeout:?}\n--- log ---\n{}",
            self.log()
        );
    }

    /// The crash under test: SIGKILL, no grace of any kind.
    fn sigkill(&mut self) {
        self.child
            .signal(libc::SIGKILL)
            .expect("kill(SIGKILL) failed");
        let _ = self.child.wait();
    }

    fn stop(&mut self) {
        let _ = self.child.signal(libc::SIGTERM);
        // `wait_timeout` escalates to SIGKILL itself if the grace runs
        // out, which is what the hand-rolled loop below used to do.
        let _ = self.child.wait_timeout(Duration::from_secs(15));
    }
}

/// Extract the invocation id from the daemon log — the single
/// invocation each scenario creates. Reading it from the log (rather
/// than list output) keeps the assertion surface on the operator
/// verbs themselves.
fn invocation_id_from_log(log: &str) -> String {
    let marker = "\"invocation_id\":\"";
    let start = log.find(marker).expect("no invocation_id in daemon log") + marker.len();
    log[start..start + 36].to_string()
}

/// Drive one invocation into the Ambiguous state: trigger the probe
/// agent, let the mock hand it a long-running exec, SIGKILL the
/// daemon mid-dispatch, restart, and wait for recovery to classify.
/// Returns the restarted daemon and the invocation id.
async fn crash_into_ambiguous(
    scratch: &Scratch,
    nats_url: &str,
    mock: &MockAnthropicServer,
) -> (Daemon, String) {
    // Turn 1: the model asks for a sleep long enough that the kill
    // always lands mid-dispatch.
    mock.push_response(MockResponse::tool_use(
        "toolu_probe_1",
        "builtin__exec",
        json!({
            "command": ["sleep", "300"],
            "cwd": scratch.path("workspace"),
        }),
        10,
        5,
    ));

    let mut daemon = Daemon::spawn(scratch, nats_url, "daemon-first.log");
    daemon
        .await_log("- edge is listening on ", Duration::from_secs(30))
        .await;
    daemon.pair(scratch);

    // Hand the invocation to the DAEMON over the trigger wire — the
    // same `fq.trigger.<agent>` subject the watcher and fq-cron
    // publish on. (`fq trigger` the CLI verb runs the agent
    // in-process instead, which is exactly not this test.)
    let nats = async_nats::connect(nats_url)
        .await
        .expect("connect to test broker");
    nats.publish(
        "fq.trigger.resume-probe",
        serde_json::to_vec(&json!("run the probe")).unwrap().into(),
    )
    .await
    .expect("publish trigger");
    nats.flush().await.expect("flush trigger publish");

    // The dispatched WAL row is written when the tool is handed off —
    // this log line is the runner announcing exactly that handoff.
    daemon
        .await_log(
            "model produced tool calls; dispatching",
            Duration::from_secs(30),
        )
        .await;
    // Give the exec child a beat to actually spawn so the kill lands
    // squarely inside the dispatch, not on its doorstep.
    tokio::time::sleep(Duration::from_millis(500)).await;

    let invocation_id = invocation_id_from_log(&daemon.log());

    // While the tool is genuinely RUNNING, resume must refuse: the
    // WAL shape (dispatched-without-completed) is identical to a
    // crash, and only the owning worker's liveness tells them apart.
    // Injecting under a live worker would put two drivers on one
    // invocation.
    let live = run_fq(scratch, nats_url, &["invocation", "resume", &invocation_id]);
    assert!(
        !live.status.success(),
        "resume of a LIVE invocation must be rejected"
    );
    let live_msg = format!(
        "{}{}",
        String::from_utf8_lossy(&live.stdout),
        String::from_utf8_lossy(&live.stderr)
    );
    assert!(
        live_msg.contains("executing on this daemon"),
        "live rejection should say the invocation is currently executing:\n{live_msg}"
    );

    daemon.sigkill();

    let mut restarted = Daemon::spawn(scratch, nats_url, "daemon-second.log");
    restarted
        .await_log("- edge is listening on ", Duration::from_secs(30))
        .await;
    restarted.pair(scratch);

    // Wait for the classification on the operator's own surface — the
    // same view a human triaging the crash would read.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let list = run_fq(scratch, nats_url, &["invocation", "list"]);
        if String::from_utf8_lossy(&list.stdout).contains("ambiguous") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "invocation never classified ambiguous after crash+restart\n--- daemon log ---\n{}",
            restarted.log()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    (restarted, invocation_id)
}

/// Resume, retrying while the just-crashed worker still reads
/// `alive`: ambiguous classification lands before the staleness
/// sweep flips the dead worker, so an operator (and this test)
/// resuming promptly may need one beat before the guard releases.
async fn resume_released(scratch: &Scratch, nats_url: &str, invocation_id: &str) -> Output {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let out = run_fq(
            scratch,
            nats_url,
            &[
                "invocation",
                "resume",
                invocation_id,
                "--reason",
                "e2e test",
            ],
        );
        let msg = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        if out.status.success()
            || !msg.contains("executing on this daemon")
            || Instant::now() >= deadline
        {
            return out;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// The #373 acceptance scenario: crash → Ambiguous → resume →
/// completes under its own steam, with the injected disclosure
/// asserted on the wire.
#[tokio::test(flavor = "multi_thread")]
async fn resume_recovers_ambiguous_invocation_end_to_end() {
    let server = fq_test_support::NatsServer::start();
    let nats_url = server.url().to_string();
    let mock = MockAnthropicServer::start().await;
    let scratch = Scratch::new("e2e", mock.base_url());

    let (mut daemon, invocation_id) = crash_into_ambiguous(&scratch, &nats_url, &mock).await;

    // Turn 2 (post-resume): the model, told its exec was interrupted,
    // declares the outcome — `report_outcome` is the terminal
    // declaration (a bare text turn would just be asked for another
    // turn), and the harness completes the invocation on it.
    mock.push_response(MockResponse::tool_use(
        "toolu_probe_2",
        "report_outcome",
        json!({
            "status": "success",
            "summary": "Verified the interrupted exec left no partial state; done.",
        }),
        10,
        5,
    ));

    let resume = resume_released(&scratch, &nats_url, &invocation_id).await;
    assert!(
        resume.status.success(),
        "resume failed on an ambiguous invocation: {}\n{}",
        String::from_utf8_lossy(&resume.stdout),
        String::from_utf8_lossy(&resume.stderr)
    );

    daemon
        .await_log("reducer invocation completed", Duration::from_secs(60))
        .await;

    // The wire oracle: the second model request must carry the
    // synthetic interrupted result — as a tool_result tied to the
    // stuck call id, with the disclosure text intact. This is the
    // injection contract; logs proving it happened are not enough.
    let requests = mock.received_requests();
    assert_eq!(
        requests.len(),
        2,
        "expected exactly two model calls (crash turn + post-resume turn)"
    );
    let second = requests[1].to_string();
    assert!(
        second.contains("interrupted by a runtime crash"),
        "post-resume model request lacks the interrupted-result notice:\n{second}"
    );
    assert!(
        second.contains("toolu_probe_1"),
        "injected result is not tied to the stuck tool_use id:\n{second}"
    );

    // The audit trail: operator_resumed is on the record for this
    // invocation, and the terminal state is completed — via the
    // product's own operator surfaces, not the store.
    let show = run_fq(&scratch, &nats_url, &["invocation", "show", &invocation_id]);
    let show_text = String::from_utf8_lossy(&show.stdout).to_string();
    assert!(
        show_text.contains("operator_resumed"),
        "invocation show lacks the operator_resumed audit event:\n{show_text}"
    );
    assert!(
        show_text.contains("completed"),
        "invocation did not reach completed after resume:\n{show_text}"
    );

    // The same event through the query surface (#373 acceptance):
    // `fq events query` reads the projection without NATS.
    let events = run_fq(
        &scratch,
        &nats_url,
        &[
            "events",
            "query",
            "--agent",
            "resume-probe",
            "--limit",
            "100",
        ],
    );
    assert!(
        String::from_utf8_lossy(&events.stdout).contains("operator_resumed"),
        "fq events query does not surface invocation.operator_resumed:\n{}",
        String::from_utf8_lossy(&events.stdout)
    );

    // Resuming a completed invocation must be a clean, explanatory
    // error — not a second injection.
    let again = run_fq(
        &scratch,
        &nats_url,
        &["invocation", "resume", &invocation_id],
    );
    assert!(
        !again.status.success(),
        "second resume of a completed invocation must fail"
    );

    daemon.stop();
    mock.shutdown().await;
}

/// The operator-error matrix: unknown ids and terminal states must be
/// rejected with distinct errors and zero side effects — resume is
/// precondition-gated, unlike drop's kill-switch (#107 lesson).
#[tokio::test(flavor = "multi_thread")]
async fn resume_rejects_unknown_and_dropped_invocations() {
    let server = fq_test_support::NatsServer::start();
    let nats_url = server.url().to_string();
    let mock = MockAnthropicServer::start().await;
    let scratch = Scratch::new("matrix", mock.base_url());

    let (mut daemon, invocation_id) = crash_into_ambiguous(&scratch, &nats_url, &mock).await;

    // Unknown id: rejected, and the message says so.
    let unknown = run_fq(
        &scratch,
        &nats_url,
        &[
            "invocation",
            "resume",
            "00000000-0000-7000-8000-000000000000",
        ],
    );
    assert!(
        !unknown.status.success(),
        "resume of an unknown id must fail"
    );

    // Drop wins: once the operator has issued the terminal transition,
    // resume must refuse — the no-downgrade contract seen from the
    // other side.
    let drop_out = run_fq(
        &scratch,
        &nats_url,
        &[
            "invocation",
            "drop",
            &invocation_id,
            "--reason",
            "matrix test",
        ],
    );
    assert!(
        drop_out.status.success(),
        "drop of an ambiguous invocation failed: {}",
        String::from_utf8_lossy(&drop_out.stderr)
    );

    // `drop` publishes; the coordination consumer applies. Wait for the
    // decision to be OBSERVABLE before asserting resume refuses it —
    // otherwise this races the consumer and passes only when it happens
    // to be keeping up. (That the window exists at all is its own bug,
    // filed separately: a resume issued inside it is accepted.)
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let show = run_fq(&scratch, &nats_url, &["invocation", "show", &invocation_id]);
        let text = String::from_utf8_lossy(&show.stdout).to_string();
        if text
            .lines()
            .any(|l| l.trim_start().starts_with("status:") && l.contains("failed"))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "drop never became observable:\n{text}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let resume_dropped = run_fq(
        &scratch,
        &nats_url,
        &["invocation", "resume", &invocation_id],
    );
    assert!(
        !resume_dropped.status.success(),
        "resume after drop must fail — operator terminal decisions are final"
    );
    let msg = format!(
        "{}{}",
        String::from_utf8_lossy(&resume_dropped.stdout),
        String::from_utf8_lossy(&resume_dropped.stderr)
    );
    assert!(
        !msg.contains("panicked"),
        "resume-after-drop must be a clean error, not a crash:\n{msg}"
    );

    // No injection happened: the mock never saw a second model call.
    assert_eq!(
        mock.received_requests().len(),
        1,
        "rejected resumes must not reach the model"
    );

    daemon.stop();

    // Daemon down: the verb must fail cleanly and promptly, telling
    // the operator there is no daemon — not hang and not panic.
    let down = run_fq(
        &scratch,
        &nats_url,
        &["invocation", "resume", &invocation_id],
    );
    assert!(
        !down.status.success(),
        "resume with no daemon running must fail"
    );
    let down_msg = format!(
        "{}{}",
        String::from_utf8_lossy(&down.stdout),
        String::from_utf8_lossy(&down.stderr)
    );
    assert!(
        !down_msg.contains("panicked"),
        "daemon-down resume must be a clean error:\n{down_msg}"
    );

    // The #374 resurrection regression: restart after the drop. The
    // startup reconciliation must close the worker row from the
    // authoritative owner status BEFORE recovery classifies, so the
    // dropped invocation neither re-reports ambiguous nor renders a
    // live execution — on any restart, forever.
    // Subscribe before spawning: `system.recovery` is emitted after the
    // worker scan completes, so unlike the serving banner it is a barrier
    // for the reconciliation this assertion depends on.
    let recovery_client = async_nats::connect(&nats_url)
        .await
        .expect("connect for recovery barrier");
    let mut recovery = recovery_client
        .subscribe("fq.system.recovery")
        .await
        .expect("subscribe to recovery barrier");
    recovery_client
        .flush()
        .await
        .expect("flush recovery subscription");
    let mut third = Daemon::spawn(&scratch, &nats_url, "daemon-third.log");
    third
        .await_log("- edge is listening on ", Duration::from_secs(30))
        .await;
    tokio::time::timeout(Duration::from_secs(30), recovery.next())
        .await
        .expect("startup recovery did not complete within 30s")
        .expect("recovery subscription ended before startup recovery");
    third.pair(&scratch);
    let list = run_fq(&scratch, &nats_url, &["invocation", "list"]);
    let list_text = String::from_utf8_lossy(&list.stdout).to_string();
    assert!(
        !list_text.contains("ambiguous"),
        "dropped invocation resurrected as ambiguous after restart:\n{list_text}"
    );
    assert!(
        list_text.contains("failed"),
        "dropped invocation lost its terminal status after restart:\n{list_text}"
    );
    let show = run_fq(&scratch, &nats_url, &["invocation", "show", &invocation_id]);
    let show_text = String::from_utf8_lossy(&show.stdout).to_string();
    assert!(
        !show_text.contains("Live execution"),
        "dropped invocation still renders a live execution after restart:\n{show_text}"
    );
    third.stop();

    mock.shutdown().await;
}

/// A failed post-injection re-drive must FAIL the invocation cleanly
/// (terminal, visible, re-resume rejected) — never leave it limbo.
/// The injection itself still succeeds and is durable; the verb
/// reports it; the model failure surfaces in the daemon log; and the
/// terminal state closes the recovery loop without another operator
/// action being possible or needed. (Byte-identical replay of the
/// injected result is pinned at the runner seam:
/// `injected_interrupted_result_reaches_replay_byte_identical`.)
#[tokio::test(flavor = "multi_thread")]
async fn failed_redrive_fails_the_invocation_cleanly() {
    let server = fq_test_support::NatsServer::start();
    let nats_url = server.url().to_string();
    let mock = MockAnthropicServer::start().await;
    let scratch = Scratch::new("replay", mock.base_url());

    let (mut daemon, invocation_id) = crash_into_ambiguous(&scratch, &nats_url, &mock).await;

    // Nothing queued: the detached re-drive exhausts its model retries.
    // The verb still succeeds — it reports the INJECTION, which is
    // already durable by the time it replies.
    let resume = resume_released(&scratch, &nats_url, &invocation_id).await;
    assert!(
        resume.status.success(),
        "resume (the injection) should succeed even though the model is down: {}",
        String::from_utf8_lossy(&resume.stderr)
    );
    daemon
        .await_log("operator resume failed", Duration::from_secs(60))
        .await;

    // The invocation lands terminal-failed on the operator surface —
    // not limbo, not ambiguous, not silently gone.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let list = run_fq(&scratch, &nats_url, &["invocation", "list"]);
        if String::from_utf8_lossy(&list.stdout).contains("failed") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "invocation never reached failed after the re-drive died\n--- daemon log ---\n{}",
            daemon.log()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // Terminal means terminal: no second resume.
    let again = run_fq(
        &scratch,
        &nats_url,
        &["invocation", "resume", &invocation_id],
    );
    assert!(
        !again.status.success(),
        "resume of a terminally-failed invocation must be rejected"
    );

    daemon.stop();
    mock.shutdown().await;
}

/// #107 live-drop contract: the runner is the liveness authority, so a bare
/// drop is side-effect free while active; explicit --live lets the current
/// tool finish (matching drain semantics), then stops before the next step.
#[tokio::test(flavor = "multi_thread")]
async fn live_drop_requires_opt_in_halts_and_stays_terminal_after_restart() {
    let server = fq_test_support::NatsServer::start();
    let nats_url = server.url().to_string();
    let mock = MockAnthropicServer::start().await;
    let scratch = Scratch::new("live-drop", mock.base_url());

    mock.push_response(MockResponse::tool_use(
        "toolu_live_drop",
        "builtin__exec",
        json!({
            "command": ["sleep", "5"],
            "cwd": scratch.path("workspace"),
        }),
        10,
        5,
    ));
    // Queued but must NEVER be consumed: if the halt really preempts at
    // the boundary, the invocation never asks for another turn. Without
    // this the mock would be exhausted and the invocation would die on
    // its own — making "it stopped" indistinguishable from "it ran out".
    mock.push_response(MockResponse::text(
        "this turn must never be requested",
        10,
        5,
    ));

    let mut daemon = Daemon::spawn(&scratch, &nats_url, "daemon-live-drop.log");
    daemon
        .await_log("- edge is listening on ", Duration::from_secs(30))
        .await;
    daemon.pair(&scratch);
    let nats = async_nats::connect(&nats_url)
        .await
        .expect("connect broker");
    nats.publish(
        "fq.trigger.resume-probe",
        serde_json::to_vec(&json!("run the probe")).unwrap().into(),
    )
    .await
    .expect("publish trigger");
    nats.flush().await.expect("flush trigger");
    daemon
        .await_log(
            "model produced tool calls; dispatching",
            Duration::from_secs(30),
        )
        .await;
    let invocation_id = invocation_id_from_log(&daemon.log());

    let bare = run_fq(&scratch, &nats_url, &["invocation", "drop", &invocation_id]);
    assert!(!bare.status.success(), "bare live drop must be rejected");
    let bare_msg = format!(
        "{}{}",
        String::from_utf8_lossy(&bare.stdout),
        String::from_utf8_lossy(&bare.stderr)
    );
    assert!(bare_msg.contains("currently running"), "{bare_msg}");
    assert!(bare_msg.contains("--live"), "{bare_msg}");
    assert!(
        !run_fq(&scratch, &nats_url, &["invocation", "show", &invocation_id])
            .stdout
            .windows("operator_recovered".len())
            .any(|w| w == b"operator_recovered"),
        "rejected bare drop published a terminal audit event"
    );

    let forced = run_fq(
        &scratch,
        &nats_url,
        &[
            "invocation",
            "drop",
            &invocation_id,
            "--live",
            "--reason",
            "test halt",
        ],
    );
    assert!(
        forced.status.success(),
        "forced live drop failed: {}",
        String::from_utf8_lossy(&forced.stderr)
    );
    daemon
        .await_log(
            "operator halt — stopping invocation at step boundary",
            Duration::from_secs(30),
        )
        .await;

    // The preemption proof: the second response is still sitting in the
    // queue, so only the opening turn was ever requested.
    assert_eq!(
        mock.received_requests().len(),
        1,
        "the halt did not preempt — the invocation consumed another model turn"
    );

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let show = run_fq(&scratch, &nats_url, &["invocation", "show", &invocation_id]);
        let text = String::from_utf8_lossy(&show.stdout).to_string();
        // The status LINE, not merely the word somewhere in the output
        // (`archived:` and event rows carry it too).
        if text
            .lines()
            .any(|l| l.trim_start().starts_with("status:") && l.contains("failed"))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "live drop never landed terminal:\n{text}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    daemon.stop();
    // Observe the recovery scan itself rather than sleeping after the
    // serving banner and hoping detached recovery has caught up.
    let recovery_client = async_nats::connect(&nats_url)
        .await
        .expect("connect for recovery barrier");
    let mut recovery = recovery_client
        .subscribe("fq.system.recovery")
        .await
        .expect("subscribe to recovery barrier");
    recovery_client
        .flush()
        .await
        .expect("flush recovery subscription");
    let mut restarted = Daemon::spawn(&scratch, &nats_url, "daemon-live-drop-restart.log");
    restarted
        .await_log("- edge is listening on ", Duration::from_secs(30))
        .await;
    tokio::time::timeout(Duration::from_secs(30), recovery.next())
        .await
        .expect("startup recovery did not complete within 30s")
        .expect("recovery subscription ended before startup recovery");
    restarted.pair(&scratch);
    assert!(
        !restarted.log().contains("resuming invocation"),
        "dropped invocation resurrected after restart:\n{}",
        restarted.log()
    );
    let resume = run_fq(
        &scratch,
        &nats_url,
        &["invocation", "resume", &invocation_id],
    );
    assert!(!resume.status.success(), "terminal live-drop was resumable");

    restarted.stop();
    mock.shutdown().await;
}

/// The trigger every admission test publishes for its *second* run, so the
/// two runs' model requests can be told apart: the first one's trigger
/// says "run the probe", which this does not contain.
const SECOND_TRIGGER: &str = "run the second probe";

/// Publish `payload` as a trigger for the probe agent, over the wire the
/// watcher and fq-cron use.
async fn trigger_probe(nats_url: &str, payload: &str) {
    let nats = async_nats::connect(nats_url)
        .await
        .expect("connect to test broker");
    nats.publish(
        "fq.trigger.resume-probe",
        serde_json::to_vec(&json!(payload)).unwrap().into(),
    )
    .await
    .expect("publish trigger");
    nats.flush().await.expect("flush trigger publish");
}

/// Watch for the probe agent's `tool.dispatched` events from now on. The
/// runner publishes one only after that call's `dispatched` WAL write has
/// committed, and then writes nothing to the WAL until the tool returns.
/// The client comes back too, so the subscription outlives this call.
async fn watch_tool_dispatches(nats_url: &str) -> (async_nats::Client, async_nats::Subscriber) {
    let nats = async_nats::connect(nats_url)
        .await
        .expect("connect to test broker");
    let dispatches = nats
        .subscribe("fq.agent.resume-probe.tool.dispatched")
        .await
        .expect("subscribe to tool dispatches");
    nats.flush().await.expect("flush the subscription");
    (nats, dispatches)
}

/// Wait until the run holding the worker has its tool call recorded as
/// dispatched, so it is inside its `sleep` and writing nothing.
///
/// A resume issued earlier — on the "dispatching" log line, which comes
/// before that write — can meet the holder's write with its own and fail
/// as `database is locked` (see #1011). This waits for the moment the
/// holder is quiet rather than retrying the resume, which would hide that.
async fn await_holder_inside_its_tool(dispatches: &mut async_nats::Subscriber) {
    tokio::time::timeout(Duration::from_secs(30), dispatches.next())
        .await
        .expect("the holder's tool call is recorded dispatched within 30s")
        .expect("the dispatch subscription is open");
}

/// The probe's way to end an invocation: declare it done.
fn report_done(id: &str) -> MockResponse {
    MockResponse::tool_use(
        id,
        "report_outcome",
        json!({ "status": "success", "summary": "done" }),
        10,
        5,
    )
}

/// The probe asks to `sleep` for `secs` in its workspace: the run holds its
/// worker for that long.
fn sleep_for(scratch: &Scratch, id: &str, secs: u32) -> MockResponse {
    MockResponse::tool_use(
        id,
        "builtin__exec",
        json!({
            "command": ["sleep", secs.to_string()],
            "cwd": scratch.path("workspace"),
        }),
        10,
        5,
    )
}

/// Wait until the daemon has logged `n` completed invocations.
async fn await_completions(daemon: &mut Daemon, n: usize, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let done = daemon.log().matches("reducer invocation completed").count();
        if done >= n {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{done} of {n} invocations completed within {timeout:?}\n--- log ---\n{}",
            daemon.log()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Which run each model request belonged to, in the order the mock was
/// asked: `second` for the run [`SECOND_TRIGGER`] started, `first`
/// otherwise.
fn request_owners(mock: &MockAnthropicServer) -> Vec<&'static str> {
    mock.received_requests()
        .iter()
        .map(|r| {
            if r.to_string().contains(SECOND_TRIGGER) {
                "second"
            } else {
                "first"
            }
        })
        .collect()
}

/// **#994, startup recovery.** At the default worker cap of 1, a run that
/// recovery resumes holds the one worker permit, and a trigger pulled
/// after the restart does not start until the resumed run gives it back.
///
/// The first daemon is drained (SIGTERM) while the probe's `sleep` runs,
/// so the invocation suspends at the step boundary after it and is
/// recovered as a safe resume. The restarted daemon resumes it into a
/// second, longer `sleep`. The second trigger is published before the
/// restarted daemon starts, so it is waiting on the broker for the
/// dispatcher's first pull. Before #994 recovery spawned the resume outside the
/// permit, so the second trigger started at once and asked the model in
/// the middle of the resumed run's sleep.
#[tokio::test(flavor = "multi_thread")]
async fn a_recovered_run_holds_the_only_worker_permit_until_it_finishes() {
    let server = fq_test_support::NatsServer::start();
    let nats_url = server.url().to_string();
    let mock = MockAnthropicServer::start().await;
    let scratch = Scratch::new("recovered-first", mock.base_url());

    mock.push_response(sleep_for(&scratch, "toolu_before_drain", 3));
    let mut daemon = Daemon::spawn(&scratch, &nats_url, "daemon-first.log");
    daemon
        .await_log("- edge is listening on ", Duration::from_secs(30))
        .await;
    daemon.pair(&scratch);
    trigger_probe(&nats_url, "run the probe").await;
    daemon
        .await_log(
            "model produced tool calls; dispatching",
            Duration::from_secs(30),
        )
        .await;
    daemon.stop();
    assert!(
        daemon
            .log()
            .contains("draining — suspending invocation at step boundary"),
        "the drain did not suspend the invocation\n--- log ---\n{}",
        daemon.log()
    );
    assert_eq!(
        mock.received_requests().len(),
        1,
        "one turn before the drain"
    );

    // The resumed run's two turns and the second run's one. Which response
    // each request gets is the mock's order, not this list's intent, so
    // the shapes are interchangeable where it matters: the last two both
    // end the invocation that asks.
    mock.push_response(sleep_for(&scratch, "toolu_after_restart", 6));
    mock.push_response(report_done("toolu_resumed_done"));
    mock.push_response(report_done("toolu_second_done"));

    // Published while no daemon runs, so it is already on the broker when
    // the next one starts: the real case after downtime, and the one where
    // the dispatcher's first pull and recovery's resume start closest.
    trigger_probe(&nats_url, SECOND_TRIGGER).await;
    let mut restarted = Daemon::spawn(&scratch, &nats_url, "daemon-second.log");
    await_completions(&mut restarted, 2, Duration::from_secs(60)).await;

    let owners = request_owners(&mock);
    assert_eq!(
        owners,
        ["first", "first", "first", "second"],
        "the second trigger asked the model while the recovered run held the only worker \
         permit: it started beside it instead of after it\n--- log ---\n{}",
        restarted.log()
    );

    restarted.stop();
    mock.shutdown().await;
}

/// **#994, `fq invocation resume`.** At the default worker cap of 1, with
/// another run holding the one worker permit, an operator's resume is
/// accepted at once and waits for the permit: the resumed invocation asks
/// the model only after the run ahead of it has finished.
///
/// Before #994 the re-drive was spawned outside the permit and asked the
/// model in the middle of the other run's `sleep`.
#[tokio::test(flavor = "multi_thread")]
async fn an_operator_resume_waits_for_the_worker_permit() {
    let server = fq_test_support::NatsServer::start();
    let nats_url = server.url().to_string();
    let mock = MockAnthropicServer::start().await;
    let scratch = Scratch::new("resume-queued", mock.base_url());

    let (mut daemon, invocation_id) = crash_into_ambiguous(&scratch, &nats_url, &mock).await;

    // The run that holds the worker: a sleep long enough that a resume
    // issued once it has started is certainly issued before it ends. The
    // last two responses are interchangeable for the same reason as above.
    mock.push_response(sleep_for(&scratch, "toolu_holder", 8));
    mock.push_response(report_done("toolu_holder_done"));
    mock.push_response(report_done("toolu_resumed_done"));
    let (_nats, mut dispatches) = watch_tool_dispatches(&nats_url).await;
    trigger_probe(&nats_url, SECOND_TRIGGER).await;
    // Not the "dispatching" log line, which precedes the holder's WAL
    // write: see #1011, and `await_holder_inside_its_tool`.
    await_holder_inside_its_tool(&mut dispatches).await;

    let resume = resume_released(&scratch, &nats_url, &invocation_id).await;
    assert!(
        resume.status.success(),
        "resume failed on an ambiguous invocation: {}\n{}",
        String::from_utf8_lossy(&resume.stdout),
        String::from_utf8_lossy(&resume.stderr)
    );
    await_completions(&mut daemon, 2, Duration::from_secs(60)).await;

    let requests = mock.received_requests();
    let resumed_at = requests
        .iter()
        .position(|r| r.to_string().contains("interrupted by a runtime crash"))
        .expect("the resumed invocation asked the model");
    let owners = request_owners(&mock);
    assert_eq!(
        owners,
        ["first", "second", "second", "first"],
        "the resumed invocation asked the model while another run held the only worker \
         permit\n--- log ---\n{}",
        daemon.log()
    );
    assert_eq!(resumed_at, 3, "the resume's turn is the last one asked");

    daemon.stop();
    mock.shutdown().await;
}

/// **#994, a stop while an operator resume waits.** With another run
/// holding the only worker permit, `fq invocation resume` is queued, and
/// the daemon is then stopped with SIGTERM, which drains. The queued
/// re-drive lets go without running and says so, naming the invocation;
/// the interrupted result it recorded stands, so the next start's recovery
/// resumes the invocation, exactly once.
#[tokio::test(flavor = "multi_thread")]
async fn an_operator_resume_left_waiting_by_a_stop_is_resumed_once_at_the_next_start() {
    let server = fq_test_support::NatsServer::start();
    let nats_url = server.url().to_string();
    let mock = MockAnthropicServer::start().await;
    let scratch = Scratch::new("resume-stopped", mock.base_url());

    let (mut daemon, invocation_id) = crash_into_ambiguous(&scratch, &nats_url, &mock).await;
    mock.push_response(sleep_for(&scratch, "toolu_holder", 6));
    let (_nats, mut dispatches) = watch_tool_dispatches(&nats_url).await;
    trigger_probe(&nats_url, SECOND_TRIGGER).await;
    // Not the "dispatching" log line, which precedes the holder's WAL
    // write: see #1011, and `await_holder_inside_its_tool`.
    await_holder_inside_its_tool(&mut dispatches).await;
    let resume = resume_released(&scratch, &nats_url, &invocation_id).await;
    assert!(
        resume.status.success(),
        "resume failed on an ambiguous invocation: {}\n{}",
        String::from_utf8_lossy(&resume.stdout),
        String::from_utf8_lossy(&resume.stderr)
    );
    daemon
        .await_log(
            "worker permits exhausted; the resume waits for one",
            Duration::from_secs(10),
        )
        .await;

    daemon.stop();
    let log = daemon.log();
    let let_go = log
        .lines()
        .find(|l| {
            l.contains(&invocation_id) && l.contains("left in flight for the next start's recovery")
        })
        .unwrap_or_else(|| {
            panic!(
                "no line says the queued re-drive was left for the next start\n--- log ---\n{log}"
            )
        });
    assert!(
        let_go.contains(r#""resume":"operator""#),
        "the line names the operator's resume: {let_go}"
    );
    assert!(
        !log.lines()
            .any(|l| l.contains(&invocation_id) && l.contains("resuming reducer invocation")),
        "the stopped daemon never resumed it\n--- log ---\n{log}"
    );
    assert_eq!(
        mock.received_requests().len(),
        2,
        "the crashed turn and the holder's: the queued re-drive never asked the model"
    );

    // The next start resumes both — the holder the drain suspended, and the
    // invocation whose interrupted result is recorded — and each ends.
    mock.push_response(report_done("toolu_after_restart_1"));
    mock.push_response(report_done("toolu_after_restart_2"));
    let mut restarted = Daemon::spawn(&scratch, &nats_url, "daemon-third.log");
    await_completions(&mut restarted, 2, Duration::from_secs(60)).await;
    let resumed_turns = mock
        .received_requests()
        .iter()
        .filter(|r| r.to_string().contains("interrupted by a runtime crash"))
        .count();
    assert_eq!(
        resumed_turns,
        1,
        "the interrupted invocation was resumed exactly once\n--- log ---\n{}",
        restarted.log()
    );

    restarted.stop();
    mock.shutdown().await;
}

/// The agent whose WAL replays into an event too large for the broker.
const OVERSIZED_AGENT: &str = "oversized-probe";

/// The bus of the daemon that left the WAL behind: it takes every event
/// of the run and dies at the `tool.result`, which it never publishes.
/// The tool's answer is already in the WAL by then (the completed row is
/// written first), so the run is left in flight with the answer recorded.
struct DiesAtTheToolResult;

#[async_trait::async_trait]
impl fq_runtime::bus::EventSink for DiesAtTheToolResult {
    async fn publish(
        &self,
        event: &fq_runtime::events::Event,
    ) -> Result<u64, fq_runtime::bus::BusError> {
        match event.payload {
            fq_runtime::events::EventPayload::ToolResult(_) => Err(
                fq_runtime::bus::BusError::Publish("the daemon died here".to_string()),
            ),
            _ => Ok(0),
        }
    }
}

/// Leave the WAL a daemon that died mid-run would: `OVERSIZED_AGENT` asked
/// to read `file`, the read answered with all of it, and the daemon died
/// before publishing the answer. Run on the real runner, with a tool-result
/// cap raised past the file so the whole answer is recorded, as it would
/// be on a daemon configured with a cap above its broker's `max_payload`.
/// Returns the invocation left in flight.
async fn leave_a_wal_with_a_large_answer(scratch: &Scratch, file: &std::path::Path) -> uuid::Uuid {
    use fq_runtime::events::{MessageToolCall, StopReason, TokenUsage, ToolCallId};
    use fq_runtime::{
        ChatResponse, Harness, ModelPricing, PricingTable, ReducerContext, ReducerRunner,
        RunnerConfig, RuntimeDbPaths, ToolRegistry, WorkerStore,
    };

    let wal = std::sync::Arc::new(
        WorkerStore::open(&RuntimeDbPaths::under(&scratch.path("cache")).worker)
            .await
            .expect("open the worker store"),
    );
    let mut prices = std::collections::HashMap::new();
    prices.insert(
        "claude-haiku-4-5".to_string(),
        ModelPricing {
            input_per_million: 1.0,
            output_per_million: 5.0,
            cache_read_per_million: None,
            cache_write_per_million: None,
            cache_write_1h_per_million: None,
        },
    );
    let runner = ReducerRunner::new(
        std::sync::Arc::new(
            ReducerContext::builder()
                .tools(std::sync::Arc::new(ToolRegistry::with_builtins()))
                .build(),
        ),
        std::sync::Arc::new(
            RunnerConfig::builder()
                .event_sink(std::sync::Arc::new(DiesAtTheToolResult))
                .pricing(std::sync::Arc::new(PricingTable::from_map(prices)))
                .store(wal.clone())
                .worker_id(fq_runtime::worker::WorkerId::new("daemon-that-died").unwrap())
                .tool_limits(fq_runtime::tools::ToolCallLimits {
                    max_result_bytes: 8 * 1024 * 1024,
                    ..Default::default()
                })
                .build(),
        ),
        Harness::new(),
    );
    let mut registry = fq_runtime::agent::AgentRegistry::new();
    registry.load_file(&scratch.path("agents").join(format!("{OVERSIZED_AGENT}.md")));
    assert!(registry.errors().is_empty(), "{:?}", registry.errors());
    let agent = registry
        .get_loaded(&fq_runtime::agent::AgentId::new(OVERSIZED_AGENT).unwrap())
        .expect("the probe agent is loaded")
        .agent
        .clone();

    let llm = fq_runtime::llm::fixture::FixtureClient::new();
    llm.push_response(ChatResponse {
        parts: fq_runtime::events::assistant_parts(
            None,
            vec![MessageToolCall {
                tool_call_id: ToolCallId::new("toolu_read_big").unwrap(),
                tool_name: "builtin__file_read".to_string(),
                parameters: json!({ "path": file }),
            }],
        ),
        stop_reason: StopReason::ToolUse,
        usage: TokenUsage {
            input_tokens: 10,
            output_tokens: 5,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cache_write_5m_tokens: None,
            cache_write_1h_tokens: None,
            reasoning_tokens: None,
        },
        reported_cost_usd: None,
    });
    let died = runner
        .run(
            &agent,
            &llm,
            fq_runtime::events::TriggerSource::Manual,
            None,
            json!("read the big file"),
        )
        .await;
    assert!(
        matches!(died, Err(fq_runtime::ExecutorError::Bus(_))),
        "the daemon dies at the tool.result: {died:?}"
    );
    let in_flight = wal.find_in_flight_invocations().await.unwrap();
    assert_eq!(in_flight.len(), 1, "one run left in flight");
    in_flight[0].invocation_id.parse().unwrap()
}

/// Every `failed` and `invocation.ambiguous` published for
/// `OVERSIZED_AGENT` since the subscription, as `(event_type, invocation
/// id, event)`.
type Seen = std::sync::Arc<std::sync::Mutex<Vec<(&'static str, uuid::Uuid, serde_json::Value)>>>;

async fn record_outcomes(nats_url: &str) -> Seen {
    let bus = fq_runtime::EventBus::connect(nats_url)
        .await
        .expect("connect to the test broker");
    let mut stream = bus
        .subscribe(format!("fq.agent.{OVERSIZED_AGENT}.>"))
        .await
        .expect("subscribe to the probe's events");
    let seen: Seen = Default::default();
    let sink = seen.clone();
    tokio::spawn(async move {
        let _bus = bus;
        while let Some(event) = stream.next().await {
            let Ok(event) = event else { continue };
            let kind = match event.payload {
                fq_runtime::events::EventPayload::Failed(_) => "failed",
                fq_runtime::events::EventPayload::InvocationAmbiguous(_) => "invocation_ambiguous",
                fq_runtime::events::EventPayload::LlmRequest(_) => "llm_request",
                _ => continue,
            };
            let value = serde_json::to_value(&event).unwrap();
            sink.lock()
                .unwrap()
                .push((kind, event.envelope.invocation_id, value));
        }
    });
    seen
}

fn seen_of(seen: &Seen, kind: &str, invocation_id: uuid::Uuid) -> Vec<serde_json::Value> {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|(k, id, _)| *k == kind && *id == invocation_id)
        .map(|(_, _, event)| event.clone())
        .collect()
}

/// #828 at the daemon: a WAL whose replay rebuilds an event the broker
/// refuses. A daemon died with a tool's answer of 1.2 MB recorded and
/// unpublished; the broker is a stock one, whose `max_payload` is 1 MiB.
/// The restarted daemon resumes the run, the replay rebuilds the next
/// `llm.request` with the answer in it, and the broker refuses it.
///
/// Before #828 that refusal was transient and left no terminal event:
/// the row stayed in flight, and every start resumed it into the same
/// refusal. Now the first start ends the run with one `failed` of kind
/// `payload_too_large` naming the `llm.request`, and reports nothing
/// ambiguous: the resume returns an error, but recovery reads the worker
/// row and finds the run ended. The next start finds nothing in flight:
/// no resume, nothing ambiguous, no second `failed`.
#[tokio::test(flavor = "multi_thread")]
async fn a_replay_into_an_oversized_event_fails_once_and_is_not_resumed_again() {
    let server = fq_test_support::NatsServer::start();
    let nats_url = server.url().to_string();
    let mock = MockAnthropicServer::start().await;
    let scratch = Scratch::new("oversized", mock.base_url());
    let file = scratch.path("workspace").join("big.txt");
    std::fs::write(&file, "a".repeat(1_200_000)).unwrap();
    std::fs::write(
        scratch.path("agents").join(format!("{OVERSIZED_AGENT}.md")),
        format!(
            "---\nname: {OVERSIZED_AGENT}\nmodel: claude-haiku-4-5\ntools:\n  - builtin__file_read\n\
             sandbox:\n  fs_read:\n    - {}\nbudget: 1.00\n---\n\nRead the file you are told to read.\n",
            scratch.path("workspace").display()
        ),
    )
    .unwrap();
    let invocation = leave_a_wal_with_a_large_answer(&scratch, &file).await;
    let seen = record_outcomes(&nats_url).await;

    // ---- The first start: the resume ends the run. ----
    let mut first = Daemon::spawn(&scratch, &nats_url, "daemon-oversized-first.log");
    let deadline = Instant::now() + Duration::from_secs(60);
    while seen_of(&seen, "failed", invocation).is_empty() {
        if let Some(status) = first.child.try_wait().expect("poll daemon") {
            panic!("daemon exited ({status:?})\n--- log ---\n{}", first.log());
        }
        assert!(
            Instant::now() < deadline,
            "no failed for the resumed run within 60s\n--- log ---\n{}",
            first.log()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // Recovery decides what to report once the resume returns. This run
    // has ended, so it says so in the log and publishes nothing; wait for
    // that decision rather than for an event that must not come, then a
    // margin for anything else still on its way to the subscription.
    first
        .await_log(
            "but the invocation has ended; not reporting it ambiguous",
            Duration::from_secs(30),
        )
        .await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    first.stop();

    let failed = seen_of(&seen, "failed", invocation);
    assert_eq!(failed.len(), 1, "one failed: {failed:#?}");
    let payload = &failed[0]["payload"]["payload"];
    assert_eq!(payload["error_kind"], "payload_too_large", "{payload}");
    assert_eq!(payload["detail"]["kind"], "payload_too_large");
    assert_eq!(payload["detail"]["event_type"], "llm_request");
    assert_eq!(
        payload["detail"]["limit_bytes"],
        1024 * 1024,
        "a stock broker"
    );
    assert!(
        payload["detail"]["size_bytes"].as_u64().unwrap() > 1_200_000,
        "{payload}"
    );
    assert!(
        seen_of(&seen, "llm_request", invocation).is_empty(),
        "the refused request never reached the stream"
    );
    assert_eq!(
        mock.received_requests().len(),
        0,
        "the model is never asked"
    );
    // The resume returned an error, but recovery reads the worker row,
    // finds the run ended, and reports nothing ambiguous.
    assert!(
        seen_of(&seen, "invocation_ambiguous", invocation).is_empty(),
        "the start that ends the run reports nothing ambiguous"
    );
    let row = fq_runtime::WorkerStore::open(
        &fq_runtime::RuntimeDbPaths::under(&scratch.path("cache")).worker,
    )
    .await
    .unwrap()
    .get_invocation_state(&invocation.to_string())
    .await
    .unwrap()
    .expect("the terminal row stays: its archive is too large to deliver (see #981)");
    assert!(row.terminal_at.is_some(), "the row is terminal: {row:?}");
    assert_eq!(row.phase, "failed");

    // ---- The next start: nothing in flight. ----
    let recovery_client = async_nats::connect(&nats_url)
        .await
        .expect("connect for the recovery barrier");
    let mut recovery = recovery_client
        .subscribe("fq.system.recovery")
        .await
        .expect("subscribe to the recovery barrier");
    recovery_client
        .flush()
        .await
        .expect("flush the subscription");
    let mut next = Daemon::spawn(&scratch, &nats_url, "daemon-oversized-next.log");
    let message = tokio::time::timeout(Duration::from_secs(30), recovery.next())
        .await
        .expect("startup recovery within 30s")
        .expect("the recovery subscription stays open");
    let report: serde_json::Value = serde_json::from_slice(&message.payload).unwrap();
    assert_eq!(
        report["payload"]["payload"]["total"], 0,
        "nothing is left in flight to resume or report: {report}"
    );
    // A resume, had one started, would have published by now.
    tokio::time::sleep(Duration::from_secs(2)).await;
    next.stop();
    assert!(
        !next.log().contains("resuming reducer invocation"),
        "the run was resumed again:\n{}",
        next.log()
    );
    assert_eq!(
        seen_of(&seen, "failed", invocation).len(),
        1,
        "no second failed"
    );
    assert!(
        seen_of(&seen, "invocation_ambiguous", invocation).is_empty(),
        "the next start reports nothing ambiguous either"
    );

    mock.shutdown().await;
}

// ---- Issue 1070: what the coordination consumer had not folded when the
// daemon stopped is folded before the next start's recovery decides ----

/// Drain one probe run to a step boundary and stop the daemon, which
/// leaves the run's WAL row in flight for the next start to resume, and
/// say which run it was. The model was asked once.
async fn suspend_one_run(scratch: &Scratch, nats_url: &str, mock: &MockAnthropicServer) -> String {
    mock.push_response(sleep_for(scratch, "toolu_before_the_stop", 1));
    let mut daemon = Daemon::spawn(scratch, nats_url, "daemon-first.log");
    daemon
        .await_log("- edge is listening on ", Duration::from_secs(30))
        .await;
    daemon.pair(scratch);
    trigger_probe(nats_url, "run the probe").await;
    daemon
        .await_log(
            "model produced tool calls; dispatching",
            Duration::from_secs(30),
        )
        .await;
    daemon.stop();
    let log = daemon.log();
    assert!(
        log.contains("draining — suspending invocation at step boundary"),
        "the drain did not suspend the run\n--- log ---\n{log}"
    );
    assert_eq!(
        mock.received_requests().len(),
        1,
        "one turn before the stop"
    );
    invocation_id_from_log(&log)
}

/// Publish `payload` for the probe run `invocation_id` while no daemon
/// runs: on the stream, and folded by no coordination consumer, which is
/// what a daemon that died just after publishing it leaves.
async fn publish_while_stopped(
    nats_url: &str,
    invocation_id: &str,
    payload: fq_runtime::events::EventPayload,
) {
    let bus = fq_runtime::EventBus::connect(nats_url)
        .await
        .expect("connect to the test broker");
    bus.publish(&fq_runtime::events::Event::new(
        fq_runtime::agent::AgentId::new("resume-probe").unwrap(),
        uuid::Uuid::parse_str(invocation_id).unwrap(),
        payload,
    ))
    .await
    .expect("publish onto the event stream");
}

/// Start the next daemon over what [`suspend_one_run`] and
/// [`publish_while_stopped`] left, and say how many runs its recovery
/// found in flight (`system.recovery`'s `total`). The model is given an
/// answer that ends the run, in case it is resumed.
async fn restart_and_count_in_flight(
    scratch: &Scratch,
    nats_url: &str,
    mock: &MockAnthropicServer,
) -> (Daemon, u64) {
    restart_logging_to(scratch, nats_url, mock, "daemon-second.log").await
}

/// [`restart_and_count_in_flight`], logging to `log_name`.
async fn restart_logging_to(
    scratch: &Scratch,
    nats_url: &str,
    mock: &MockAnthropicServer,
    log_name: &str,
) -> (Daemon, u64) {
    mock.push_response(report_done("toolu_after_the_restart"));
    let client = async_nats::connect(nats_url)
        .await
        .expect("connect for the recovery report");
    let mut recovery = client
        .subscribe("fq.system.recovery")
        .await
        .expect("subscribe to the recovery report");
    client.flush().await.expect("flush the subscription");
    let mut daemon = Daemon::spawn(scratch, nats_url, log_name);
    let message = tokio::time::timeout(Duration::from_secs(60), recovery.next())
        .await
        .expect("startup recovery reports within 60s")
        .expect("the recovery subscription stays open");
    let report: serde_json::Value = serde_json::from_slice(&message.payload).unwrap();
    let total = report["payload"]["payload"]["total"]
        .as_u64()
        .unwrap_or_else(|| panic!("system.recovery carries a total: {report}"));
    daemon
        .await_log("- edge is listening on ", Duration::from_secs(30))
        .await;
    (daemon, total)
}

/// Wait until `fq invocation show` reports `invocation_id` failed.
async fn await_shown_failed(scratch: &Scratch, nats_url: &str, invocation_id: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let show = run_fq(scratch, nats_url, &["invocation", "show", invocation_id]);
        let text = String::from_utf8_lossy(&show.stdout).to_string();
        if text
            .lines()
            .any(|l| l.trim_start().starts_with("status:") && l.contains("failed"))
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the run is never shown failed:\n{text}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Once the daemon has stopped: the run's WAL row is finished, or gone,
/// since the archive hand-off deletes a finished row once the control
/// plane has acknowledged its archive.
async fn assert_wal_row_finished(scratch: &Scratch, invocation_id: &str) {
    let row = fq_runtime::WorkerStore::open(
        &fq_runtime::RuntimeDbPaths::under(&scratch.path("cache")).worker,
    )
    .await
    .expect("open the worker store")
    .get_invocation_state(invocation_id)
    .await
    .expect("read the run's WAL row");
    assert!(
        row.as_ref().is_none_or(|row| row.terminal_at.is_some()),
        "the run's WAL row is still in flight: {row:?}"
    );
}

/// The next start resumed nothing: no resume was logged, and the model was
/// asked only the turn before the stop.
async fn assert_nothing_resumed(daemon: &Daemon, mock: &MockAnthropicServer) {
    // A resume, had one started, would have asked the model by now.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let log = daemon.log();
    assert!(
        !log.contains("resuming reducer invocation"),
        "the run was resumed\n--- log ---\n{log}"
    );
    assert_eq!(
        mock.received_requests().len(),
        1,
        "the model was asked again after the restart\n--- log ---\n{log}"
    );
}

/// **Issue 1070, item 3: a drop on the stream that no consumer folded.**
/// The run is suspended at a step boundary and the daemon stopped; its
/// drop is then published while no daemon runs, as when the daemon dies
/// just after the drop went out. The next start folds the drop before its
/// recovery classifies anything: the drop marks the run's WAL row
/// terminal, so recovery finds nothing in flight and resumes nothing, and
/// the run reads failed.
///
/// Before, recovery classified and resumed the run first, and the
/// coordination consumer folded the drop after, under a run already
/// going.
#[tokio::test(flavor = "multi_thread")]
async fn a_drop_on_the_stream_is_folded_before_the_next_start_resumes_the_run() {
    let server = fq_test_support::NatsServer::start();
    let nats_url = server.url().to_string();
    let mock = MockAnthropicServer::start().await;
    let scratch = Scratch::new("drop-unfolded", mock.base_url());

    let invocation_id = suspend_one_run(&scratch, &nats_url, &mock).await;
    publish_while_stopped(
        &nats_url,
        &invocation_id,
        fq_runtime::events::EventPayload::InvocationOperatorRecovered(
            fq_runtime::events::InvocationOperatorRecoveredPayload {
                action: "drop".to_string(),
                final_phase: "failed".to_string(),
                reason: Some("dropped while the daemon was down".to_string()),
                requested_by: None,
                archive: None,
                totals: None,
            },
        ),
    )
    .await;

    let (mut daemon, in_flight) = restart_and_count_in_flight(&scratch, &nats_url, &mock).await;
    assert_eq!(
        in_flight,
        0,
        "recovery found the dropped run in flight: it classified before the drop was \
         folded\n--- log ---\n{}",
        daemon.log()
    );
    await_shown_failed(&scratch, &nats_url, &invocation_id).await;
    assert_nothing_resumed(&daemon, &mock).await;

    daemon.stop();
    assert_wal_row_finished(&scratch, &invocation_id).await;
    mock.shutdown().await;
}

/// **Issue 1070, item 5: the run's own `failed` on the stream that no
/// consumer folded.** A run that fails part-way through a step publishes
/// `failed` before it marks its WAL row, and the daemon can die between.
/// The next start folds the `failed` before its recovery classifies
/// anything: the ownership row records the ending, recovery marks the WAL
/// row terminal from it and resumes nothing, and the run reads failed.
///
/// Before, recovery resumed the run first; the consumer then folded the
/// old `failed` under the resumed run, and the run's own later ending was
/// refused as a second one.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_on_the_stream_is_folded_before_the_next_start_resumes_the_run() {
    let server = fq_test_support::NatsServer::start();
    let nats_url = server.url().to_string();
    let mock = MockAnthropicServer::start().await;
    let scratch = Scratch::new("failed-unfolded", mock.base_url());

    let invocation_id = suspend_one_run(&scratch, &nats_url, &mock).await;
    publish_while_stopped(
        &nats_url,
        &invocation_id,
        fq_runtime::events::EventPayload::Failed(fq_runtime::events::FailedPayload {
            error_kind: fq_runtime::events::FailureKind::LlmError,
            error_message: "the provider refused the request".to_string(),
            phase: fq_runtime::events::FailurePhase::LlmRequest,
            partial_totals: fq_runtime::events::InvocationTotals::default(),
            detail: None,
        }),
    )
    .await;

    let (mut daemon, in_flight) = restart_and_count_in_flight(&scratch, &nats_url, &mock).await;
    assert_eq!(
        in_flight,
        0,
        "recovery found the failed run in flight: it classified before the `failed` was \
         folded\n--- log ---\n{}",
        daemon.log()
    );
    await_shown_failed(&scratch, &nats_url, &invocation_id).await;
    assert_nothing_resumed(&daemon, &mock).await;

    daemon.stop();
    assert_wal_row_finished(&scratch, &invocation_id).await;
    mock.shutdown().await;
}

/// Publish, while no daemon runs, an event declaring a schema version this
/// build does not read: the coordination consumer halts on it and folds
/// nothing after it.
async fn publish_an_event_this_build_cannot_read(nats_url: &str) {
    let bus = fq_runtime::EventBus::connect(nats_url)
        .await
        .expect("connect to the test broker");
    let mut event = serde_json::to_value(fq_runtime::events::Event::new(
        fq_runtime::agent::AgentId::new("resume-probe").unwrap(),
        uuid::Uuid::now_v7(),
        fq_runtime::events::EventPayload::HostNotice(fq_runtime::events::HostNoticePayload {
            kind: "from_a_newer_build".to_string(),
            body: String::new(),
        }),
    ))
    .unwrap();
    event["envelope"]["schema_version"] = json!(99);
    bus.jetstream()
        .publish(
            "fq.agent.resume-probe.host_notice",
            event.to_string().into(),
        )
        .await
        .expect("publish")
        .await
        .expect("stored");
}

/// **Issue 1070: a run the fold cannot reach in time is held, and named,
/// at every start.** The stopped daemon left an event this build cannot
/// read ahead of the run's drop, so the coordination consumer halts and
/// never folds the drop. With the wait bounded at one second, the next
/// start still boots and serves, finds the run in flight, and resumes
/// nothing: it logs the run at error by id. The start after it, behind the
/// same event, does the same.
///
/// Before, the run was resumed at once, its drop never folded.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_the_fold_cannot_reach_in_time_is_held_and_named_at_every_start() {
    use std::io::Write as _;

    let server = fq_test_support::NatsServer::start();
    let nats_url = server.url().to_string();
    let mock = MockAnthropicServer::start().await;
    let scratch = Scratch::new("held-unfolded", mock.base_url());

    let invocation_id = suspend_one_run(&scratch, &nats_url, &mock).await;
    publish_an_event_this_build_cannot_read(&nats_url).await;
    publish_while_stopped(
        &nats_url,
        &invocation_id,
        fq_runtime::events::EventPayload::InvocationOperatorRecovered(
            fq_runtime::events::InvocationOperatorRecoveredPayload {
                action: "drop".to_string(),
                final_phase: "failed".to_string(),
                reason: Some("dropped while the daemon was down".to_string()),
                requested_by: None,
                archive: None,
                totals: None,
            },
        ),
    )
    .await;
    let mut config = std::fs::OpenOptions::new()
        .append(true)
        .open(scratch.path("fq.toml"))
        .expect("open fq.toml");
    writeln!(config, "\n[worker]\nrecovery_backlog_wait_secs = 1").unwrap();
    drop(config);

    for log_name in ["daemon-second.log", "daemon-third.log"] {
        let (mut daemon, in_flight) =
            restart_logging_to(&scratch, &nats_url, &mock, log_name).await;
        assert_eq!(
            in_flight,
            1,
            "{log_name}: recovery finds the run in flight\n--- log ---\n{}",
            daemon.log()
        );
        let log = daemon.log();
        assert!(
            log.lines().any(|l| l.contains(r#""level":"ERROR""#)
                && l.contains(&invocation_id)
                && l.contains("not resuming this invocation at startup")),
            "{log_name}: no error line names the held run\n--- log ---\n{log}"
        );
        assert_nothing_resumed(&daemon, &mock).await;
        daemon.stop();
    }
    mock.shutdown().await;
}

/// The client binary. `CARGO_BIN_EXE_*` only names binaries of the
/// package the test lives in, and `fq` is `fq-cli`'s — but both land in
/// the same target directory, so the daemon's own path names it.
#[allow(dead_code)]
fn fq_client_binary() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_BIN_EXE_fqd")).with_file_name("fq")
}
