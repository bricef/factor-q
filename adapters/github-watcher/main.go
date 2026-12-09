package main

import (
	"context"
	"flag"
	"fmt"
	"log/slog"
	"net"
	"os"
	"os/signal"
	"runtime"
	"runtime/debug"
	"strconv"
	"strings"
	"syscall"
	"time"
)

func main() {
	if err := run(os.Args[1:]); err != nil {
		fmt.Fprintln(os.Stderr, "github-watcher:", err)
		os.Exit(1)
	}
}

// buildVersion returns the git revision this binary was built from,
// read from the VCS info Go embeds by default when building inside a
// git tree (`-buildvcs`). Degrades to "unknown" when unavailable (e.g.
// a build outside version control). A "-dirty" suffix marks an
// uncommitted working tree — the same convention as `fq`.
func buildVersion() string {
	info, ok := debug.ReadBuildInfo()
	if !ok {
		return "unknown"
	}
	rev, modified := "", ""
	for _, s := range info.Settings {
		switch s.Key {
		case "vcs.revision":
			rev = s.Value
		case "vcs.modified":
			modified = s.Value
		}
	}
	if rev == "" {
		return "unknown"
	}
	if len(rev) > 12 {
		rev = rev[:12]
	}
	if modified == "true" {
		rev += "-dirty"
	}
	return rev
}

// releaseVersion and buildTarget are stamped by `just build-watcher`
// (`-ldflags -X`): the workspace's release version and the Rust target
// triple the binary was built for, so --version reads as fq's does. A
// plain `go build` leaves the version "unknown" and names the target by
// GOOS/GOARCH.
var (
	releaseVersion = "unknown"
	buildTarget    = ""
)

// versionLine is what --version prints: "github-watcher <version>
// (<commit> <target>)", the form fq and fqd use, so a bundle or an image
// says which release it holds as well as which commit (#1185).
func versionLine() string {
	target := buildTarget
	if target == "" {
		target = runtime.GOOS + "/" + runtime.GOARCH
	}
	return fmt.Sprintf("github-watcher %s (%s %s)", releaseVersion, buildVersion(), target)
}

func run(args []string) error {
	for _, a := range args {
		if a == "-version" || a == "--version" {
			fmt.Println(versionLine())
			return nil
		}
		// The container's HEALTHCHECK: ask the running process, from the
		// same environment, and exit 0 on healthy (health.go). Like
		// --version, answered before flag parsing so it needs no --repo.
		if a == "-probe" || a == "--probe" {
			return probe(envOr(healthBindEnv, defaultHealthBind))
		}
	}
	// `verdict` is answered before flag parsing, like --version and
	// --probe: it is a pure computation over facts on stdin, needs no
	// --repo, no token and no broker, and must not inherit the poll
	// loop's configuration.
	if len(args) > 0 && args[0] == "verdict" {
		return runVerdictCmd(args[1:])
	}
	cfg, natsURL, healthBind, err := configFromArgs(args)
	if err != nil {
		return err
	}
	log := slog.New(slog.NewTextHandler(os.Stderr, nil))

	pub, err := NewNatsTriggerPublisher(natsURL, log)
	if err != nil {
		return err
	}
	defer pub.Close()

	// Liveness for the supervisor: the broker connection, and the poll
	// loop having completed a cycle within three intervals. Bound before
	// anything else starts, so a taken port is a startup error.
	health := NewHealth(pub.Conn(), 3*cfg.PollInterval)
	var healthLn net.Listener
	if healthBind != "" {
		healthLn, err = listenHealth(healthBind)
		if err != nil {
			return err
		}
	}

	source, err := NewGhCliIssueSource(cfg.Repo)
	if err != nil {
		return err
	}
	w := &Watcher{
		Source:    source,
		Publisher: pub,
		Reviewer:  source,
		Config:    cfg,
		Log:       log,
		Heartbeat: health.Tick,
		Connected: pub.Connected,
	}

	ctx, stop := signal.NotifyContext(context.Background(), syscall.SIGINT, syscall.SIGTERM)
	defer stop()

	if healthLn != nil {
		go func() {
			if err := serveHealth(ctx, healthLn, health, log); err != nil && ctx.Err() == nil {
				log.Error("health endpoint stopped", "err", err)
			}
		}()
	}

	// Observe the outcomes of what we trigger: subscribe to the agent's
	// lifecycle events and drive the issue off `in-progress` on
	// completion/failure. Runs alongside the poll loop; a subscription
	// error ends its goroutine but does not stop polling (the review
	// retained-event reconcile is the backstop for missed events).
	if cfg.MergeVerdicts {
		sweeper := NewMergeVerdictSweeper(source, cfg, log)
		// The rubric half is opt-in through the environment alone, and
		// its absence is said once here rather than in every comment's
		// worth of logs.
		if scorer, ok := NewRubricScorer(); ok {
			sweeper.Rubric = scorer
			log.Info("merge-verdict rubric enabled", "rubric", RubricPath, "model", TypeSafeModel)
		} else {
			log.Info("merge-verdict rubric not configured; the deterministic verdict is unaffected", "env", TypeSafeKeyEnv)
		}
		w.MergeVerdicts = sweeper
		log.Info("advisory merge-verdict sweep enabled", "policy", PolicyPath, "areas", AreasPath)
	}

	reactor := NewOutcomeReactor(source, cfg, log)
	// Stamp invocation provenance on the PR the agent opened (issue
	// #162) — same gh-backed source, optional and best-effort.
	reactor.Stamper = source
	outcomes := NewNatsOutcomeSource(pub.Conn(), cfg.TaskTemplate, log)
	w.Reconciler = &InProgressReconciler{
		Source: source, History: NewNatsInvocationHistory(pub.Conn(), outcomes),
		Config: cfg, Log: log,
	}
	go func() {
		if err := reactor.Run(ctx, outcomes); err != nil && ctx.Err() == nil {
			log.Error("outcome observer stopped", "err", err)
		}
	}()

	// A cancelled context is a clean stop, not an error.
	if err := w.Run(ctx); err != nil && ctx.Err() == nil {
		return err
	}
	return nil
}

// configFromArgs parses config from flags, each with an env fallback.
// Returns the Config, the NATS URL and the health endpoint's bind ("" =
// no endpoint).
func configFromArgs(args []string) (Config, string, string, error) {
	fs := flag.NewFlagSet("github-watcher", flag.ContinueOnError)
	pollDefault, err := envDurationOr("GHW_POLL", 60*time.Second)
	if err != nil {
		return Config{}, "", "", err
	}
	maxPerPollDefault, err := envIntOr("GHW_MAX_PER_POLL", 3)
	if err != nil {
		return Config{}, "", "", err
	}
	maxRetriesDefault, err := envIntOr("GHW_MAX_RETRIES", 2)
	if err != nil {
		return Config{}, "", "", err
	}
	reconcileAfterDefault, err := envDurationOr("GHW_RECONCILE_AFTER", 4*time.Hour)
	if err != nil {
		return Config{}, "", "", err
	}
	repo := fs.String("repo", envOr("GHW_REPO", ""), "GitHub repo owner/name (env GHW_REPO)")
	agent := fs.String("agent", envOr("GHW_AGENT", "m0-issue-fix"), "target factor-q agent id (env GHW_AGENT)")
	natsURL := fs.String("nats-url", envOr("GHW_NATS_URL", "nats://127.0.0.1:4222"), "NATS URL (env GHW_NATS_URL)")
	ready := fs.String("ready-label", envOr("GHW_READY_LABEL", "status:ready"), "label that triggers (env GHW_READY_LABEL)")
	inProgress := fs.String("in-progress-label", envOr("GHW_IN_PROGRESS_LABEL", "status:in-progress"), "label applied on trigger (env GHW_IN_PROGRESS_LABEL)")
	inReview := fs.String("in-review-label", envOr("GHW_IN_REVIEW_LABEL", "status:in-review"), "label applied when the agent completes / opens its PR (env GHW_IN_REVIEW_LABEL)")
	failed := fs.String("failed-label", envOr("GHW_FAILED_LABEL", "status:failed"), "label applied when retries are exhausted or the failure is terminal (env GHW_FAILED_LABEL)")
	done := fs.String("done-label", envOr("GHW_DONE_LABEL", "status:done"), "label applied when the proposed PR merges (env GHW_DONE_LABEL)")
	poll := fs.Duration("poll", pollDefault, "poll interval, >= 60s (env GHW_POLL)")
	maxPerPoll := fs.Int("max-per-poll", maxPerPollDefault, "max triggers per poll, 0 = unbounded (env GHW_MAX_PER_POLL)")
	maxRetries := fs.Int("max-retries", maxRetriesDefault, "bounded auto-retry budget for a transiently-failed issue (env GHW_MAX_RETRIES)")
	reconcileAfter := fs.Duration("reconcile-after", reconcileAfterDefault, "age before an eventless in-progress issue is recovered (env GHW_RECONCILE_AFTER)")
	template := fs.String("task-template", envOr("GHW_TASK_TEMPLATE", "Implement the fix described in GitHub issue #%d."), "trigger payload template; %d is the issue number (env GHW_TASK_TEMPLATE)")
	hold := fs.String("hold-label", envOr("GHW_HOLD_LABEL", "hold"), "label a human puts on a PR to withhold it from the merge verdict's checks (env GHW_HOLD_LABEL)")
	mergeVerdicts := fs.Bool("merge-verdicts", envBoolOr("GHW_MERGE_VERDICTS", true), "run the advisory merge-verdict sweep over open fleet PRs; --merge-verdicts=false opts out (env GHW_MERGE_VERDICTS)")
	healthBind := fs.String("health-bind", envOr(healthBindEnv, defaultHealthBind), "loopback address for GET /healthz, the probe the container's HEALTHCHECK runs; empty disables (env "+healthBindEnv+")")

	if err := fs.Parse(args); err != nil {
		return Config{}, "", "", err
	}
	if *repo == "" {
		return Config{}, "", "", fmt.Errorf("--repo (or GHW_REPO) is required, e.g. bricef/factor-q")
	}
	if !strings.Contains(*repo, "/") {
		return Config{}, "", "", fmt.Errorf("--repo must be owner/name, got %q", *repo)
	}
	if *poll < MinPollInterval {
		return Config{}, "", "", fmt.Errorf("--poll must be >= %s to respect GitHub rate limits, got %s", MinPollInterval, *poll)
	}
	if *reconcileAfter <= 0 {
		return Config{}, "", "", fmt.Errorf("--reconcile-after must be > 0, got %s", *reconcileAfter)
	}
	if *maxRetries < 0 {
		return Config{}, "", "", fmt.Errorf("--max-retries must be >= 0, got %d", *maxRetries)
	}
	if err := validateTaskTemplate(*template); err != nil {
		return Config{}, "", "", err
	}
	return Config{
		Repo:               *repo,
		TargetAgent:        *agent,
		ReadyLabel:         *ready,
		InProgressLabel:    *inProgress,
		InReviewLabel:      *inReview,
		FailedLabel:        *failed,
		DoneLabel:          *done,
		PollInterval:       *poll,
		MaxTriggersPerPoll: *maxPerPoll,
		MaxRetries:         *maxRetries,
		ReconcileAfter:     *reconcileAfter,
		TaskTemplate:       *template,
		HoldLabel:          *hold,
		MergeVerdicts:      *mergeVerdicts,
	}, *natsURL, *healthBind, nil
}

func envOr(key, def string) string {
	if v := os.Getenv(key); v != "" {
		return v
	}
	return def
}

// envBoolOr reads a boolean flag default from the environment. Unlike
// the int and duration readers it cannot fail: an unparseable value is
// treated as the default and the flag's own parser reports a bad `-flag=`
// value. The sweep it gates writes only an advisory label and comment, so
// refusing to start over a typo in an optional switch would be the worse
// failure.
func envBoolOr(key string, def bool) bool {
	switch strings.ToLower(os.Getenv(key)) {
	case "1", "true", "yes", "on":
		return true
	case "0", "false", "no", "off":
		return false
	default:
		return def
	}
}

func envIntOr(key string, def int) (int, error) {
	v := os.Getenv(key)
	if v == "" {
		return def, nil
	}
	n, err := strconv.Atoi(v)
	if err != nil {
		return 0, fmt.Errorf("invalid %s=%q: expected integer: %w", key, v, err)
	}
	return n, nil
}

func envDurationOr(key string, def time.Duration) (time.Duration, error) {
	v := os.Getenv(key)
	if v == "" {
		return def, nil
	}
	d, err := time.ParseDuration(v)
	if err != nil {
		return 0, fmt.Errorf("invalid %s=%q: expected duration: %w", key, v, err)
	}
	return d, nil
}

// validateTaskTemplate enforces the outcome contract on the trigger
// template: exactly one %d and no other % sequence. %% is rejected too:
// fmt renders it as a literal percent, which issueNumberFromTemplate —
// matching the template text literally — could never recover an issue
// number across, silently stranding every triggered issue.
func validateTaskTemplate(template string) error {
	placeholders := 0
	for i := 0; i < len(template); i++ {
		if template[i] != '%' {
			continue
		}
		if i+1 >= len(template) {
			return fmt.Errorf("--task-template has invalid format verb in %q", template)
		}
		i++
		if template[i] != 'd' {
			return fmt.Errorf("--task-template allows no %% sequence other than a single %%d, got %q", template)
		}
		placeholders++
	}
	if placeholders != 1 {
		return fmt.Errorf("--task-template must contain exactly one %%d for the issue number, got %q", template)
	}
	return nil
}
