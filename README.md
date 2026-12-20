# zed-titlebarless

[Zed](https://github.com/zed-industries/zed) stable for macOS (Apple Silicon) with one goal: every row of the window does useful work.

Zed without the title bar: titlebarless, title-less, no titlebar, hidden or hide title bar, compact title bar — the title bar contents live in the status bar instead.

This fork keeps a small set of requested layout changes and fixes for terminal persistence and remote reconnection. It follows upstream rather than developing a separate editor.

**Download:** [latest release](https://github.com/warelik/zed-titlebarless/releases/latest)

## Title bar → status bar

```json
"title_bar_to_status_bar": true
```

Add it to `settings.json`; there is no Settings UI entry. macOS only: Windows and Linux draw their window controls in the title bar, so they ignore it (this fork releases for macOS only). Nothing is removed — it's re-composed:

- the title bar contents (project and branch pickers, collab, user and app menus) move into the status bar, and their popovers open upward;
- the freed row goes to the editor;
- the traffic lights get their own room in the top-left corner (threads sidebar, left dock or the first tab bar; a top-left pane without a tab bar and zoomed panes and panels get a row of the tab bar height), so nothing overlaps;
- that room and the empty part of tab bars drag the window.

Off by default; off means stock Zed. Upstream PR: [zed-industries/zed#65471](https://github.com/zed-industries/zed/pull/65471).

Left: stock. Right: `title_bar_to_status_bar: true`.

Threads sidebar on the left:
![Threads sidebar on the left](screenshots/1-sidebar-left.png)

Left dock closed, tabs start after the traffic lights:
![Left dock closed](screenshots/2-dock-closed.png)

Left dock open:
![Left dock open](screenshots/3-left-dock.png)

Popovers open upward from the status bar:
![Branch picker from the status bar](screenshots/4-popover.png)

## Also in this build

Without any setting:

- The threads sidebar minimum width is halved (200 → 100 px). The clamp also applies to `agent.threads_sidebar.default_width`, so its valid range now starts at 100. This is intentional with `compact` and `in_agent_panel` disabled too; those switches control layout, not this independent width change.
- Single-line editors (such as the threads sidebar search) reserve one em instead of two after the text.
- A flat light theme, Mono Light, is bundled. It only appears in the theme picker (`"theme": "Mono Light"`); the default theme is unchanged.
- Auto-update uses this repository's immutable releases. Same-version fixes use the native GitHub `release.id` without changing Zed's upstream version; SSH remoting still downloads the official remote server. Already-installed clients learn this comparison on a one-time install or their next ordinary higher-upstream-version update.
- Managed terminal threads created or restored in the agent panel keep their shell in a [shpool](https://github.com/shell-pool/shpool) session when `shpool` is on the host's `PATH`, so they can survive restarts and dropped SSH connections. Closing one with its × button completes only once all of its managed shell generations are accounted for. Terminal tabs dragged into the agent panel remain non-persistent and follow the terminal’s native close decision. Completed tasks retain their output according to their hide setting; ordinary interactive shells still close on a normal exit. New threads without shpool run a plain shell as before. Each managed session retains its original absolute shpool client and socket in recoverable metadata; changing project roots, PATH or XDG settings cannot retarget its destructive close. When it observes an existing shell, Restore reattaches through that locator. If the shell status is uncertain, the thread keeps its record and does not automatically create a shell. An explicit Restart may create a replacement with a new session name and keeps any unresolved older locators for later cleanup. No terminal environment or credentials are copied into the locator. Legacy records without it require a positive session-UUID match before adoption; an absent or ambiguous legacy session keeps its record until it can be resolved. Probe errors are surfaced instead of silently falling back to a plain shell; probe and close commands that do not complete time out after 17 seconds. A timed-out close keeps its metadata and can be retried.
- Archiving a local or SSH thread hides it from the active thread list and leaves linked worktrees and their files in place. Reopen the thread from history to return to the checkout at its original path. Discarding an SSH draft also leaves its worktree in place.
- Threads archived by an older build may still have saved Git checkpoints. Reopening one can recover that checkpoint. If recovery fails, Zed keeps the archive so you can retry.
- Manual and automatic SSH reconnect stop retrying after a password prompt is canceled or unavailable, or after an authentication failure is verified. A retry action remains available with the actual disconnect reason; transient failures continue retrying with backoff.
- On macOS `--user-data-dir` also holds the logs, as documented, so a second instance no longer writes into the default instance's `Zed.log`.

For new managed shells, shpool's `forward_env` setting controls which variables
the shpool client passes to the shell. Terminal settings alone do not make all
project variables available inside the session. To pass a specific variable
already available to the client, add its name on the host running shpool (the
SSH host for remote projects), for example `forward_env = ["MY_PROJECT_MODE"]`
in `~/.config/shpool/config.toml` (or under `$XDG_CONFIG_HOME` when set). Shpool
may write forwarded values to a session file; only list variables you intend
to share this way.

Zed does not auto-activate the selected Python environment in a new managed
shpool shell or reapply it on reconnect. In a POSIX-compatible shell, activate
an existing project `.venv` once from the project root with
`. .venv/bin/activate`. Reconnecting to the same running shell keeps its
activation.

### Optional density settings

Every setting below defaults to stock Zed. None of them has a Settings UI entry: edit `settings.json`. They are part of the patches in [`patches/`](patches).

```json
{
  "title_bar_to_status_bar": true,
  "tabs": { "min_width": 120, "max_width": 200 },
  "tab_bar": { "pinned_tab_chips": true, "unpinned_tab_chips": true, "max_tab_rows": 2 },
  "toolbar": { "compact": true },
  "panel_rows_tab_height": true,
  "agent": { "threads_sidebar": { "compact": true, "in_agent_panel": true } },
  "shadows": { "project_panel": false, "minimap": false }
}
```

| Setting | Default | Effect |
| --- | --- | --- |
| `title_bar_to_status_bar` | `false` | See above. macOS only. |
| `tabs.min_width` / `tabs.max_width` | `null` | Clamp tab width in px; `null` keeps tabs as wide as their title. With a maximum, editor and terminal titles are truncated in the middle. |
| `tab_bar.pinned_tab_chips` / `tab_bar.unpinned_tab_chips` | `false` | Render the pinned or unpinned tabs as borderless chips that hug their content, as tall as the toolbar's default buttons. |
| `tab_bar.max_tab_rows` | `1` | When both `tabs.min_width` and `tabs.max_width` are set, wrap overflowing unpinned editor and terminal tabs (and the agent panel's unified session tab strip) onto up to `N` rows using equal `1 / capacity` grid columns (including a separate or pinned-only editor tab row, and without a trailing minimum filler gap in the agent panel) before compressing to `min_width` and scrolling the last row (`0` behaves as `1`). Tab-bar action buttons stay visible regardless of focus so row widths do not shift when switching focus. |
| `toolbar.compact` | `false` | The pane toolbar gets the height of the tab bar: no vertical padding, no gap above secondary rows, and search rows, errors, hints and banners are sized to the tab height, so a single-row toolbar equals the tab bar. The search bar above an agent panel terminal is compacted too. |
| `panel_rows_tab_height` | `false` | Every row in the project, git and outline panels takes the tab bar height. |
| `agent.threads_sidebar.compact` | `false` | Each thread is one row at the tab bar height; hovering a thread shows its metadata and actions instead of the title. Project group headers and the "No threads yet" row take the same height. |
| `agent.threads_sidebar.in_agent_panel` | `false` | The threads sidebar is not shown; all project threads and terminals appear as one unified wrapped session tab strip at the top of the agent panel, in place of the thread title. Row 0 holds the macOS traffic-light spacer (when overlaid) and the panel controls (`+`, zoom, `⋯`); rows 1..N span the full panel width. Tabs are grouped in `project_groups` order and ordered by creation time within each group. Sessions with default titles display the folder name; tooltips show the full `host:path`. One `+` menu creates a session in the current folder or opens another folder/SSH project (restoring existing sessions or prompting what to open when a folder has none). Closing the last session of a project removes its group from the window; right-click → Close Project detaches it without deleting saved sessions. Local files and settings open in the same window while keeping the session strip visible and the last active session rendered in the agent panel. Background disconnected remote workspaces hibernate cleanly to dormant tabs. |
| `shadows.project_panel` | `true` | `false` removes the shadow under the sticky folder rows of the project panel. |
| `shadows.minimap` | `true` | `false` removes the shadow around the minimap. |

See [Known limitations](RELEASE_NOTES.md#known-limitations).

## Install

1. Open `Zed.dmg` and drag Zed to Applications. It replaces the official Zed.app: same bundle id, same settings and data.
2. The build is ad-hoc signed and not notarized, so remove the quarantine flag once:

   ```sh
   xattr -dr com.apple.quarantine /Applications/Zed.app
   ```

## How it's built

- [`patches/`](patches) holds the minimal ordered patch series on one supported upstream snapshot. The workflow selects an exact stable source SHA, applies the patches in filename order, and records the resulting patch-set digest.
- [`.github/workflows/release.yml`](.github/workflows/release.yml) obtains the exact private lifecycle source named by the public lock file; the loader verifies its revision and SHA-256 before import. The source is not copied into this public repository or release artifacts. It coordinates two independent exact-source Codex reviews: every new or modified patch/configuration change since the accepted baseline (or, before the first published release when `FORK_ACCEPTED_BASELINE` is absent with HTTP 404 and no non-draft release exists, the initial configuration against its native empty-tree root commit), and the complete assembled project. The full review uses a review-only commit with the exact application tree and the application commit as its sole parent. Both complete finding lists are collected before one batched repair; earlier findings remain open until an exact owner disposition records concrete code and regression evidence. No tests, compilation or builds run during this preparation.
- After both fresh review scopes and the carried finding batch are ready, the candidate is frozen against its full source identity. One final sequence runs the preserved policy tests, all Rust regressions, then the macOS Apple Silicon build, artifact inspection and checksum/provenance validation for one immutable five-asset release. Native final receipts bind each run attempt, its complete job history, and the exact candidate. If publication fails after the heavy job succeeds, the next run may download that exact run-attempt artifact only after the native ledger and artifact receipt verify it; it does not rerun tests or compilation. A failed or incomplete artifact check blocks publication and automatic expensive retries, preserving diagnostics and the last working release. The `artifact_recovery` dispatch input (`<run_id>/<run_attempt>`) republishes one such retained validated artifact under the currently checked controller only: the original candidate, run, receipt, provenance and native review/ledger identities stay frozen, the assembled product and recipe must be identical, the executing branch and trusted policy pin are rechecked at every publication boundary, and the existing macOS job is skipped without refunding its spent attempt.
- Compiler recipes come from the exact selected upstream SHA. Regression binaries use upstream's default test profile and parent CI Cargo configuration; the application uses its unmodified `script/bundle-mac` and release profile. No downstream LTO, codegen-unit, debug-info or debug-assertion overrides are added. The checked controller compares recipes during Linux preparation; proposed policy ports first pass the sandbox and then their checked controller compares recipes on Linux before activation and macOS. An obsolete controller cannot block its own reviewed replacement. The comparison runs again before compilation. All selected regressions compile in one profile, including selector-dependent UI cases. After compilation, test-binary discovery and selected runtime cases use an isolated process group and the selected upstream ordinary-case timeout (60 seconds); a timed-out group is killed and the remaining cases continue. Their failures are reported together; any missing, ignored or failed required case blocks the bundle and publication.
- Receipts identify the application and reviewed configuration. The native ledger carries failures across changed application SHAs, upstream revisions, patch digests and review PRs, and records jobs separately for every `(run_id, run_attempt)`. A retry needs one owner-authored `fork-final-retry` receipt tied to the exact candidate and latest stopped failed attempt; it must predate both the new reservation and every configured heavy job. Ordinary callbacks cannot create a grant or refund a spent attempt. The ledger is checked before reservation and again before macOS setup.
- Proposed policy runs without credentials before adoption. When the shared private source is mounted, the sandbox suppresses raw candidate test output and reports only public test filenames and suite status. Adoption compares the complete scoped product and regression Git trees, preserves every reviewed mode and blob, and updates `ZED_TRUSTED_POLICY` to the consolidated `downstream` commit with exact readback; temporary repair context cannot enter the adopted configuration. Executing-recipe checks compare the outer `test` job YAML shell against the activated candidate controller and manifest while preserving the full product recipe digest. The same final run then tests and builds the application; adopting a repair does not trigger a second test/build cycle. A policy-only change with unchanged published application inputs runs the policy suite and skips the application build.
- Native workflows default to `FORK_REPAIR_MODE=escalate`. With no coding executor configured, an upstream patch conflict, failed validation or actionable finding immediately opens one deduplicated owner issue with exact source and run evidence while retaining the last verified release; no repair PR, bot task or automatic heavy retry is started. Conflict-free updates continue automatically through the final gates. `FORK_REVIEW_MODE=none` disables external review completion only and does not provide coding repair; external bot mode remains bound to the existing native connector identity. Native Codex repair PRs are requested only when `FORK_REPAIR_MODE=bot` is explicitly selected with an available coding bot.
- Ordinary privileged preparation loads only the controller pinned by `ZED_TRUSTED_POLICY`, using the candidate checkout as data. With no trusted pin, agents use the `policy_bootstrap` dispatch only after the exact policy candidate has a verified private bundle receipt. The `verify-bootstrap-bundle` job checks both public native review contexts and the successful private validation attempt directly through the accepted private maintenance root without importing candidate controller code or relying on historical public SHAs. Preparation rechecks the pair, then activation advances the pin after the candidate is ready. In a fresh fork with no published release, the verified first publication creates `FORK_ACCEPTED_BASELINE` from the real release provenance without importing a synthetic baseline.
- Keep two permanent branches: `main` is an unmodified upstream mirror; `downstream` is the default branch holding patches, workflow and documentation. Native Codex repair PRs use temporary branches and are reviewed and selectively adopted by the workflow.
- Keep one active candidate, its two review PRs and at most one coding task. Superseded review PRs are closed and temporary refs are removed only when the shared native cleanup plan proves their exact pull-ref archive, current branch object and independent survival of any review base. Release identity includes the version, upstream, patch-set digest and exact application commit.
- The preserved real-shpool regression uses the pinned official Apple Silicon shpool fixture in an isolated daemon, home and runtime directory. CI enables that case explicitly and fails if its fixture or activation is missing; it cannot count an early return as verified daemon behavior.
- The five release assets are `Zed.dmg`, `latest.json`, `provenance.json`, `SHA256SUMS`, and the versioned debug-symbol archive. Same-version fixes advance the native GitHub release ID while preserving the official Zed version and SSH remote-server compatibility.
- The release boundary rechecks both reviews, branch identity and verified artifacts immediately before and after publication. Accepted-baseline advancement belongs to the same compensated boundary. If its write commits before a later failure, confirmed withdrawal is followed by restoration of only that publication's checkpoint; a concurrent unrelated checkpoint is refused. An uncertain restoring PATCH is read back before at most three guarded attempts. A failed post-publication check returns the candidate to draft through at most three PATCH/read-back attempts (each API call is bounded to 60 seconds), preserving its diagnostics and the previous working release. GitHub does not offer a transaction covering release, branch and review state; a concurrent invalidation can therefore cause brief visibility before withdrawal. This limitation is not an atomic-publication guarantee.
- Publication is not live installation. This workflow does not restart an editor or remote session; installation and validation of a running version are separate steps.
- [AGENTS.md](AGENTS.md) defines the maintenance, verification, recovery, and cleanup contract. The presence of a workflow does not by itself prove that the entire cycle is automated.

### Local development on macOS

Use a native Rust toolchain via `rustup`, Xcode with its macOS components and command line tools, and `cmake`. Run these commands in Bash from a clone of this fork. For a published build, take `config_sha`, `upstream_sha` and `candidate_sha` from that release's `provenance.json`. For an unpublished candidate, use the recorded configuration, upstream and application SHAs. If the configuration commit is missing locally, fetch its recorded ref with `git fetch origin <ref>` first.

```bash
config_sha=FULL_CONFIGURATION_SHA
upstream_sha=FULL_UPSTREAM_SHA
candidate_sha=FULL_APPLICATION_SHA
work="$HOME/Developer/zed-titlebarless-dev/$candidate_sha"
(
  set -euo pipefail
  export LC_ALL=C
  mkdir -p "${work%/*}"
  mkdir "$work"
  git archive "$config_sha" patches | tar -xf - -C "$work"
  git init -q "$work/app"
  cd "$work/app"
  git remote add upstream https://github.com/zed-industries/zed.git
  git fetch --filter=blob:none --depth=1 upstream "$upstream_sha"
  git checkout --detach "$upstream_sha"
  git -c 'user.name=github-actions[bot]' \
      -c 'user.email=41898282+github-actions[bot]@users.noreply.github.com' \
      -c core.hooksPath=/dev/null -c commit.gpgSign=false \
      am --committer-date-is-author-date "$work"/patches/*.patch
  test "$(git rev-parse HEAD)" = "$candidate_sha" ||
    { echo "Replayed application SHA does not match $candidate_sha" >&2; exit 1; }
) && cd "$work/app"
```

Keep this checkout at its original path for repeated edits. Build only the editor using upstream's incremental `dev` profile. The command times the build separately from launch; `cargo fetch` prepares the toolchain and dependency cache first. For a cold compile, use the default target directory on the first build or point `CARGO_TARGET_DIR` at a new empty directory, leaving the existing cache in place. For a warm compile, repeat the timed command in the same checkout and target directory after a representative edit. Record the Mac model, Rust toolchain and the edit used for the warm run.

```bash
export CARGO_TARGET_DIR="$HOME/Library/Caches/zed-titlebarless-dev/target/$candidate_sha"
dev_data="$HOME/Library/Application Support/Zed-titlebarless-dev"
cargo fetch --locked &&
  /usr/bin/time -p env ZED_RELEASE_CHANNEL=dev cargo build --locked -p zed --bin zed &&
  ZED_RELEASE_CHANNEL=dev "$CARGO_TARGET_DIR/debug/zed" --user-data-dir "$dev_data"
```

The Dev channel runs alongside the installed editor and does not check for updates. Use a scratch project and put any test settings in `$dev_data/config/settings.json`; the database, extensions and logs also use the custom directory. The cache and test data stay in place when you remove the source checkout. The Dev instance still uses the same macOS account and Keychain.

For SSH checks, use a disposable remote account or host. A debug client normally builds and uploads a separate Dev server, which can require a cross compiler. Set `ZED_BUILD_REMOTE_SERVER=never` at launch only to reuse an already provisioned matching Dev server; the Dev channel cannot download one from a release. Use the CI workflow for release validation and packaging.

For an archive check in Dev, archive a scratch thread with a linked worktree, then reopen it from history and confirm that it uses the original path with the same files and Git changes. To check old checkpoint recovery, use a scratch thread archived by an older build and keep that scratch data and Git repository available to Dev.

### Debug symbols

Each release attaches `zed-<version>-titlebarless-debug-symbols-macos-aarch64.tar.gz` containing flat DWARF symbols (`zed.dwarf`, `remote_server.dwarf`) and `UUIDS.txt`. Builds inherit the selected upstream release debug-information settings without a downstream override. The final artifact inspection requires compilation-unit debug information and matches each symbol UUID to its binary.

Only `zed.dwarf` corresponds to the shipped `Zed.app` binary. `remote_server.dwarf` is produced during packaging for the macOS remote server, but `remote_server` is not distributed in the DMG (and SSH remoting downloads upstream's official remote server), so it does not match deployed remote binaries.

To symbolicate addresses from a crash report:

```sh
# Match binary UUID from crash report against UUIDS.txt:
# (.ips reports use lowercase UUIDs with dashes; minidump IDs drop dashes.
# UUIDS.txt uses uppercase with dashes, so match case-insensitively.)
grep -i <uuid-from-crash> UUIDS.txt

# Symbolicate address using atos:
# <load-address> is the hex base address of the zed image from the crash report.
# In macOS .ips reports, "base" is decimal; convert to hex with printf '0x%x\n' <base>.
# <crash-address> is the hex instruction pointer address (base + imageOffset).
# atos outputs v0-mangled Rust names; pipe through rustfilt to demangle:
atos -o zed.dwarf -l <load-address> <crash-address> | rustfilt
```

Symbols can also be loaded into LLDB, which demangles names automatically:
```sh
lldb -o "add-dsym zed.dwarf" /Applications/Zed.app
```

### Native mirror authorization

The `main` mirror advances only by the existing exact upstream fast-forward
check. Its ref write uses the already provisioned `CODEX_REQUEST_TOKEN`: the
Actions installation token can reject upstream commits containing workflows
with `Resource not accessible by integration`. The same existing owner token
authorizes only workflow-bearing draft creation (`target_commitish` on the
patched upstream tree), release tag ref creation, and temporary review/repair
ref deletions in trusted orchestration jobs, while same-repository draft edits,
asset uploads, release state transitions, policy sandboxes and the macOS
test/bundle runner retain their existing narrower boundaries. Read operations retain their
existing credentials. The mirror contract regression verifies the write token
and preserves the refusal of divergent history; application inputs are unchanged.

Source preparation fetches the selected upstream directly and does not update
the optional `main` mirror. A denied mirror write therefore cannot stop a
reviewed release, and preparing a release does not trigger upstream workflows
on `main`. Mirror housekeeping is separate from the one final release sequence.

Native review inventories are read through the final bounded page and compared in PR-number order. API ordering changes do not invalidate unchanged sources; duplicate numbers and actual source/state changes remain errors.

Maintenance reads current exact review scopes and open carried work. Closed archived discussions are excluded. Before retiring a superseded pair, preserve its unresolved findings through the existing review-history snapshot; resolved findings are not reopened. Closed exact receipt pairs remain verifiable by their explicit PR numbers.

Final reservation readback compares immutable protocol identity and retries only the GET visibility check three times. View-specific API fields do not invalidate a saved reservation, and the POST is never repeated by that check.
