package main

import (
	"io"
	"os"
	"regexp"
	"testing"
)

// captureStdout returns what f prints to os.Stdout.
func captureStdout(t *testing.T, f func()) string {
	t.Helper()
	r, w, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	saved := os.Stdout
	os.Stdout = w
	defer func() { os.Stdout = saved }()
	f()
	if err := w.Close(); err != nil {
		t.Fatal(err)
	}
	out, err := io.ReadAll(r)
	if err != nil {
		t.Fatal(err)
	}
	return string(out)
}

// --version names the release and the commit, as fq and fqd do —
// "github-watcher <version> (<commit> <target>)" — so a bundle or an
// image says which release it holds, not only which commit (#1185). A
// test binary carries no VCS stamp, so the commit reads "unknown" here.
func TestVersionNamesTheReleaseAndTheCommit(t *testing.T) {
	out := captureStdout(t, func() {
		if err := run([]string{"--version"}); err != nil {
			t.Fatal(err)
		}
	})
	want := regexp.MustCompile(`^github-watcher \S+ \((unknown|[0-9a-f]{12})(-dirty)? \S+\)\n$`)
	if !want.MatchString(out) {
		t.Fatalf("--version printed %q, want \"github-watcher <version> (<commit> <target>)\"", out)
	}
}

// What `just build-watcher` stamps is what --version prints: the release
// version and the target triple, around the commit.
func TestVersionPrintsTheStampedReleaseAndTarget(t *testing.T) {
	savedVersion, savedTarget := releaseVersion, buildTarget
	defer func() { releaseVersion, buildTarget = savedVersion, savedTarget }()
	releaseVersion, buildTarget = "1.2.3", "x86_64-unknown-linux-musl"
	want := "github-watcher 1.2.3 (" + buildVersion() + " x86_64-unknown-linux-musl)"
	if got := versionLine(); got != want {
		t.Fatalf("versionLine() = %q, want %q", got, want)
	}
}
