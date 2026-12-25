# CI and development artifacts

The owner requested CI/CD on 2026-11-09, superseding the earlier no-CI/CD ruling.
`.github/workflows/ci.yml` runs on every push, pull-request update and manual dispatch.
Push runs build the pushed tip; a push containing several commits does not separately
build every intermediate commit. PR runs test GitHub's merge revision. Older runs are
not cancelled when a newer commit is pushed.

## What runs

GitHub hosts an Ubuntu runner and a disposable Fedora 44 x86_64 Lima VM. The VM has
real systemd, a user session, Weston and Flatpak. It needs no personal server or secrets.
`scripts/ci-setup.sh` installs the native build/test dependencies and the Flatpak
SDKs selected by the existing manifest. Run this bootstrap only in a disposable VM.
The gate step starts a headless Weston for the VM's session, because unit tests that
initialise WebKit crash without a display; the UI tests still start their own.

`scripts/ci.py test` invokes exactly `./scripts/quality.sh`, with
`AXIOMD_PERF_SOAK=1` and `RUST_TEST_THREADS=1`. This includes formatting, all-target
Clippy, workspace tests, Rust documentation tests, headless UI and existing screenshot checks, performance
budgets (including the large-document soak), engine comparison, installed Flatpak
probes, native/Flatpak parity and the pristine-source Flatpak build. The wrapper
rejects missing-tool skips and incomplete or failing gates; it retains `quality.log`.
The gate's `05-ci.sh` also tests this wrapper using executable fixture gates.

Ignored screenshot tests awaiting the owner's first visual approval remain ignored.
CI must not manufacture or approve their goldens. Existing performance ceilings remain
unchanged: a hosted runner exceeding one fails, and requires investigation rather
than a relaxed threshold. There is no promise of ARM coverage; this workflow is x86_64.

## Downloads

Open the repository's **Actions → Tests and commit artifacts → successful run**.
Under **Artifacts**, download the `axiomd-fedora44-x86_64-<commit>-<run>-<attempt>` ZIP.
A GitHub login is required. Retention is 30 days, subject to repository limits.

The ZIP contains:

- Binary RPM for Fedora 44, and its source RPM.
- Source archive of precisely the checked-out commit.
- Flatpak bundle exported from the pristine-source installation built by the gate.
- `BUILD.txt` with the full commit, version, architecture and Flatpak ref.
- `SHA256SUMS` for integrity checking after extraction.

These are unsigned development builds, not stable releases or an automatic update
repository. The RPM snapshot Release value identifies its source commit and sorts
below the corresponding stable Release=1. Flatpak bundles require the GNOME runtime;
the bundle records Flathub as the runtime provider but axiomd is not submitted there.
There is no web hosting or store publishing step.

Logs are in a separate artifact even when a job fails. Incomplete package directories
from failed builds are never uploaded as package artifacts. RPM builds execute the
spec's `%check`; exported Flatpak bundles are imported into a fresh repository to
check the export is readable. Upload and package commands stop on error.

## Activation and verification

Push the workflow and scripts to GitHub to activate push/PR runs. Manual dispatch
becomes available when the workflow is on the default branch. Actions must be enabled
for the repository, and its action policy must permit the pinned official checkout,
artifact upload and Lima setup actions. Fork PR approval follows GitHub's normal rules.

The first hosted run must validate VM bootstrap, dependencies, timing and package
creation. Local unit tests and workflow linting do not prove that hosted run passed.
CI has read-only repository permissions; it creates no release, tag or source commit.

## References

- https://github.com/lima-vm/lima-actions
- https://docs.github.com/en/actions/tutorials/store-and-share-data
- https://docs.flatpak.org/en/latest/single-file-bundles.html
