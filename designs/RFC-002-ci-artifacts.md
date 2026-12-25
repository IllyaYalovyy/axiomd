# RFC-002: Full quality gate and per-commit artifacts

| Field | Value |
|---|---|
| Status | Draft |
| Author(s) | Illya Yalovyy |
| Supersedes | Earlier no-CI/CD direction, per owner request 2026-11-09 |
| Superseded by | - |

## Summary

The owner requested CI/CD running all possible tests and publishing new artifacts
on each commit. Run the existing gate in a Fedora VM on GitHub-hosted infrastructure,
then upload RPM, source RPM, source archive and Flatpak bundle artifacts for that
revision. Flathub submission remains stopped. No external hosting is needed.

## Goals

- G1: Run the single authoritative gate, including optional performance soak tests.
- G2: Prevent skipped packaging checks or failed tests from producing downloadable packages.
- G3: Label artifacts with the tested commit and retain failure diagnostics.

## Non-Goals

- Flathub submission, signing, store distribution, or automatic stable releases.
- Application-ID, sandbox-policy or runtime migration from the stopped Flathub work.
- Approving screenshot goldens or relaxing performance ceilings for CI hardware.

## Background and Motivation

The gate drives Weston, WebKit, Flatpak and systemd sessions. Ubuntu's native GTK
baseline differs from this project's Fedora baseline. A real Fedora VM provides
systemd and nested Flatpak sandboxes without disabling application security.

## User Impact

| Audience | Impact |
|---|---|
| Developers | Every pushed branch tip and PR revision runs the gate; failed runs retain logs. |
| Testers | Download unsigned development packages from the successful Actions run. |
| Maintainers | No credentials, web host, or self-hosted runner required. |

## Considered Options

### Option A: Fedora container

Smaller startup cost, but running the existing systemd/session/sandbox tests in a
container requires additional host integration and privilege configuration.

### Option B: Fedora VM on a GitHub-hosted runner

An ordinary Fedora system supports the gate's existing assumptions. Costs more
startup time and disk, and performance budgets remain sensitive to runner speed.

## Decision

Implementation uses Option B to preserve the existing tests. This document records
the implementation approach under the owner's CI/CD request; it does not independently
ratify unrelated product decisions.

## Design

Lima starts a Fedora 44 VM with 4 CPUs, 12 GiB RAM and 80 GiB virtual disk.
Source is copied into the guest's home directory (not a host mount or /tmp, because
Flatpak host access excludes /tmp). The non-root guest user installs build dependencies,
GNOME runtime/SDK and the Rust SDK extension specified by the existing manifest.

The CI driver executes `./scripts/quality.sh` with soak tests enabled and test
threads serialized. It retains output and fails if the gate exits nonzero, reports
skipped checks, or never reports completion. Existing human-approval-only ignored
screenshot cases remain ignored; CI does not create golden baselines.

Packages are built only after this passes. Flatpak bundles export the pristine-source
installation left by the gate. RPMs use a git archive of HEAD and a generated snapshot
Release field. The tracked stable RPM spec is not rewritten by CI. Packages include
checksums and commit identity. Logs upload even on failure; packages upload only on
success. Permissions are read-only and checkout credentials are not persisted.
There is no cancellation of older runs when another commit arrives.

GitHub push events build the pushed tip, not every intermediate commit in a batched
push. PR events build GitHub's merge revision; manual dispatch is also available.
Artifacts expire after 30 days and downloading Actions artifacts requires GitHub login.

## Testing Strategy

| Risk | Test |
|---|---|
| Gate exit lost while capturing logs | Executable fixture gate prints completion then exits nonzero. |
| Missing Flatpak silently passes | Fixture gate emits each existing skip diagnostic; driver must fail and retain logs. |
| Empty gate accepted | No-op gate must fail. |
| Soak accidentally omitted | Fixture gate verifies soak and serial-test environment and leaves logged evidence. |
| Real environment or packaging incompatible | Full gate and package build in the hosted Fedora VM. |

The hosted run requires this workflow to be pushed. Local fixture tests cannot establish
VM bootstrap, hosted timing, or artifact service behavior. No successful hosted run is
claimed until observed.

## Goals Alignment

| Goal | How addressed |
|---|---|
| G1 | Reuse quality.sh, no replicated Cargo command list. |
| G2 | Strict wrapper and sequential build/upload. |
| G3 | SHA-labelled artifacts, checksums and always-collected logs. |

## Development Plan

- [x] Inspect the gate, packaging and officially documented runner options.
- [x] Implement runner setup, gate driver and package creation.
- [x] Demonstrate gate-boundary tests red then green; validate workflow syntax.
- [x] Run local quality gate and report limitations (blocked by missing native development libraries).
- [ ] Observe a hosted run after the owner pushes the workflow.

## Decisions to Ratify

None required for this implementation scope; CI/CD was explicitly requested.

## Open Questions

- Hosted performance budgets and screenshot compatibility require a real first run;
  failures remain failures and must not be silenced or re-pinned automatically.

## References

- https://github.com/lima-vm/lima-actions
- https://docs.github.com/en/actions/tutorials/store-and-share-data
- https://docs.flatpak.org/en/latest/single-file-bundles.html

## Local verification evidence (2026-11-09)

- Four gate-driver tests pass. With failure enforcement temporarily disabled,
  the negative cases fail with `AssertionError: 0 == 0` (five failing subcases).
  The success case was first observed failing before the driver existed.
- actionlint v1.7.12 accepts the workflow; Bash syntax checks and AppStream
  validation pass. Regenerating cargo-sources.json produces identical bytes.
- `./scripts/quality.sh` passes formatting, then fails in native dependency
  compilation: WebKitGTK, GtkSourceView and libspelling development packages are
  absent on this machine. Passwordless sudo is unavailable, so the machine cannot
  be bootstrapped autonomously. No native, UI, performance or package pass is claimed.
- The version moves to 2.0.0 development for the new CI/CD surface, following the
  repository's major-version rule. Rust public API surface is unchanged.
- The workflow has not been pushed or executed on GitHub. Activation and hosted
  verification remain pending; no distribution artifact has been published.

## Local verification evidence (2026-12-25)

Run in a Fedora 44 container with the packages `scripts/ci-setup.sh` installs, not in
the Lima VM. It found three defects in the first draft, all corrected:

- `systemd-coredump` is not a Fedora 44 package; `systemd-udev` carries `coredumpctl`.
- `flatpak build-import-bundle` does not create its repository, so the bundle check now
  runs `ostree init` first. Checked with a real bundle and with a corrupt one.
- Unit tests that initialise WebKit segfault without a display. The gate step now
  starts a headless Weston; with one, all 93 `axiomd` unit tests pass.

Formatting, Clippy, documentation tests and the snapshot RPM build pass. The gate as a
whole does not: nine `axiomd-app` UI tests fail with Fedora 44's current libraries, and
fail the same way on `aaa0b01`, before this change (`position` 5, `appearance`,
`chrome`, `preferences` and `window` 1 each). They are not addressed here, so the first
hosted run is expected to fail and publish no packages.

Not run: performance budgets, Flatpak builds and probes, and the VM bootstrap itself.
