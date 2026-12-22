# AGENTS.md

Guidelines for anyone, human or agent, working in this repository. This file
and the per-directory `AGENTS.md` files are the source of truth; each
`CLAUDE.md` beside them only imports its `AGENTS.md`. The nested files cover
their own subtree:

- `core/AGENTS.md` - CPU implementation rules, flag conventions, testing patterns
- `core/src/cpu/AGENTS.md` - Per-CPU file organization and instruction workflow
- `machines/AGENTS.md` - Machine/board implementation patterns
- `frontend/AGENTS.md` - SDL3 frontend specifics

## Project: Phosphor Emulator

Cycle-accurate retro CPU emulator framework in Rust with arcade machine support.

### Read-Only Inspection (sak)

Use `sak` (Swiss Army Knife for LLMs), a read-only inspection tool, when you reach for a shell CLI to *look at* something. On the maintainer's machine a pre-tool-use hook redirects common shell read commands to it and blocks the raw command; use the `sak` equivalent whether or not your setup has that hook. Mutating operations (`cargo build`, `git commit`, writing files) are unaffected.

- `ls` / `find` / `**` globs → `sak fs glob '<pattern>'`
- `cat` / `sed -n` / `head` / `tail` → prefer your file-reading tool; else `sak fs read <f> -n <lo>-<hi>` or `sak fs head|tail <f> [n]`
- `grep` / `rg` → `sak fs grep <pattern> <path>` (pass `-` to read stdin)
- `cut` / `awk '{print $n}'` → `sak fs cut -d <delim> -f <n>`
- `tree` / `ls -R` / `stat` / `wc` → `sak fs tree [path]` / `sak fs stat <path…>` / `sak fs wc`
- `git status|log|diff|blame|show` → `sak git status|log|diff|blame|show` (flags: `--staged`, `--name-only`, `--stat`)
- `jq` on `*.json` → `sak json query|keys|grep|diff|…`
- reading `Cargo.toml` / YAML / plist → `sak config query|keys|grep|diff|convert`
- `sha256sum` / `shasum` / `b3sum` → `sak hash sha256|sha1|md5|blake3 <file>`

- Discover flags with `sak <domain> <command> --help`.
- To drop a tool's stderr noise (e.g. nix's "dirty tree" warning), redirect with `2>/dev/null` — **don't** pipe through `grep -v`, the hook blocks `grep`.
- **Put `2>/dev/null` on the command that prints the noise, never on a `sak` call whose output you are about to believe.** `sak` reports a bad flag on stderr and exits 2, so a redirect turns "you used this tool wrong" into what looks exactly like "no matches found". `sak fs grep -r pattern path 2>/dev/null` prints nothing and means nothing: `-r` is not a flag, because `sak fs grep` already recurses into a directory argument. A search that comes back empty is only evidence when you have seen its stderr.
- Escape hatch when a sak path genuinely won't work under the hook: prefix the command with `SAK_HOOK_BYPASS=1`.

### Structural Code Mods (ast-grep)

`sak` is read-only; for *modifying* code across many sites, prefer `ast-grep`
(in the Nix dev shell) over hand-rolled `perl`/`sed` regexes. It matches on the
Rust AST via metavariables, so it won't fire inside comments/strings and
handles brace/bracket balancing for you — far safer than text regex for
refactors like "rewrite this call pattern" or "delete every block of this shape".

- Preview matches (read-only): `ast-grep run -p '<pattern>' -l rust <paths>`
- Rewrite (prints a diff; review it): `ast-grep run -p '<pattern>' -r '<rewrite>' -l rust <paths>`
- Apply in place once the diff looks right: add `-U` (update all).
- Metavariables are `$NAME` (single node) and `$$$NAME` (variadic), e.g.
  `ast-grep run -p 'foo($A, $B)' -r 'bar($A, $B)' -l rust`.
- **A path rename is not one codemod, and running several in a row can rewrite
  an earlier one's output.** Renaming `a::x` to `a::b::x` and then `a` to `a::c`
  turns the first result into `a::c::b::x`, because the second pattern matches
  the prefix the first just produced. This bit the `williams` move twice in one
  sitting. Either make each pattern specific enough that it cannot match its own
  output (rewrite `a::x` and `a::y` by name, never bare `a`), or run the broad
  pattern first and the narrow ones after. Re-grep between steps: the clobber is
  obvious in the output and invisible in the exit status.
- **ast-grep sees code, not tokens inside a macro call.** `foo!(a, b::TIMING)`
  does not match a path pattern for `b::TIMING`, so a codemod leaves macro
  arguments untouched the same way it leaves comments and strings untouched.
  That is the behavior we want from it, but it means a rename needs a follow-up
  pass over macro invocations, doc comments and intra-doc links. `cargo build`
  catches the macro arguments; only `cargo doc` catches the links.

Use an exact-match edit (your editor, or an agent's string-replace edit tool,
with replace-all where needed) for literal single-file substitutions; reach for
`ast-grep` when the change is pattern-shaped or spans many files. Always re-run
`cargo build`/`test` after a codemod.

**Never edit a file with `sed`, `perl`, a `python` one-liner or a shell
heredoc.** Use those two kinds of tool and nothing else. A stream editor
matches text rather than syntax, so it fires inside comments and strings, has no
idea what a balanced brace is, and reports success whether or not the pattern
matched anything: a mistyped address silently changes nothing, and an
over-broad one silently changes too much. An exact-match edit fails loudly when
its anchor is absent or ambiguous, and `ast-grep` prints a diff to review
before `-U` applies it. That difference is the whole point.

### Build & Test

```bash
cargo build                                                    # Build entire workspace
cargo test -p phosphor-core                                    # Test CPU/device changes
cargo test -p phosphor-machines                                # Test machine/board changes
cargo test -p phosphor-macros                                  # Test proc macro changes
cargo test -p phosphor-frontend                                # Test frontend changes
cargo test -p phosphor-cpu-validation                          # CPU validation (slow — only after CPU changes)
./scripts/test.sh                                              # Whole workspace minus CPU validation, two lanes (faster than cargo test)
cargo test m6809_alu_shift_test                                # Run specific test category
cargo clippy --workspace --all-features --all-targets --locked -- -D warnings  # Check code quality (exactly what CI runs)
cargo clippy --workspace --all-features --all-targets --allow-dirty --fix      # Auto-fix clippy warnings
cargo fmt                                                      # Format code
cargo run --package phosphor-frontend -- joust /path/to/roms --scale 3
cargo run -p phosphor-disasm --bin disasm -- machine --machine mariobros --region sound /path/to/roms  # Disassemble a ROM
cargo run --release -p phosphor-bench -- --roms /path/to/roms   # Benchmark emulation throughput
```

- Before/after numbers for any performance change come from `phosphor-bench`, not from the interactive profiler — it reports the fastest of N repetitions, which is the stable estimator for a deterministic workload. Always `--release`; a debug build measures a different program.

- For a whole-workspace run, `./scripts/test.sh` (from the dev shell; it takes the same arguments as `cargo test`, which replace its default selection). It runs the three CPU-heavy ROM-gated suites (audio sanity, golden frames, movies) one at a time, and every other test binary in a parallel pool beside them. With ROMs that is about 2.6 minutes of tests against about 3.8 for `cargo test`, which runs binaries one at a time. Each binary still runs in one process, as under `cargo test`; that is why it is not `cargo-nextest`, whose process per test made `audio_sanity_test` compute its shared sweep three times and was no faster. The script's header has the measurements.
- Do not run the workspace's tests with `--release`. The release profile's fat LTO links all 126 test binaries whole-program, which took a cold run to 12.5 minutes; the dev profile is already `opt-level = 2`.

- Test the crate you changed; also test downstream crates when changing `phosphor-core` or `phosphor-macros`
- `cargo clippy` must pass with no warnings. Run it with the full flag set above:
  without `-D warnings` a lint prints as a non-fatal warning locally and fails
  the build in CI, and without `--workspace` a crate you did not touch is never
  re-linted. Cargo also replays no diagnostics for a crate it considers fresh,
  so a run that prints nothing is not proof of a clean tree; `touch` the file or
  `cargo clean -p <crate>` when in doubt
- CI additionally runs clippy on current stable as an early warning, so a lint
  introduced in a newer toolchain than the pinned one can fail CI while passing
  locally. Those failures name the toolchain in the help URL
- `cargo fmt` must pass with no warnings

### Workspace Crates

| Crate                      | Purpose                                   | Dependencies                                          |
|----------------------------|-------------------------------------------|-------------------------------------------------------|
| `phosphor-core`            | CPU implementations, Bus trait, devices   | phosphor-macros                                       |
| `phosphor-macros`          | Proc macros                               | syn, quote, proc-macro2                               |
| `phosphor-machines`        | Arcade/system board implementations       | phosphor-core, phosphor-macros, inventory             |
| `phosphor-harness`         | Headless boot harness + ROM-path resolver | phosphor-core, phosphor-machines, zip                 |
| `phosphor-frontend`        | SDL3 display, audio, input, debug UI      | phosphor-core, phosphor-machines, phosphor-harness, phosphor-script, sdl3, egui, gl |
| `phosphor-cpu-validation`  | Test vector generation & validation       | phosphor-core, serde, serde_json, rand, flate2        |
| `phosphor-disasm`          | Standalone ROM disassembler CLI           | phosphor-core, phosphor-machines, phosphor-harness, phosphor-slapstic, clap |
| `phosphor-slapstic`        | Slapstic homebrew encoder: flat bank image plus switch trampolines proven on the CPU core | phosphor-core |
| `phosphor-script`          | Rhai scripting over a booted machine      | phosphor-core, phosphor-machines, phosphor-harness, phosphor-symbols, rhai |
| `phosphor-symbols`         | ELF symbol tables and DWARF lines, shared by the debugger and scripts | gimli, object                     |
| `phosphor-debugger`        | The debugger engine: every MCP tool as a synchronous method, no async runtime | phosphor-core, phosphor-machines, phosphor-script, phosphor-symbols |
| `phosphor-mcp`             | MCP server over stdio for agents          | phosphor-debugger, rmcp, tokio                        |
| `phosphor-bench`           | Headless emulation throughput benchmark   | phosphor-harness, clap                                |
| `phosphor-sound-compare`   | Discrete-voice capture (`sndcmp`) + the coverage catalog in `targets.toml` | phosphor-core, phosphor-machines, phosphor-harness |
| `cross-validation`         | C++ cross-validate against ref emulators  | (non-Cargo, uses Makefile)                            |

- Never create circular dependencies between crates

### Nix Dev Environment

The repo ships a `flake.nix` that pins the toolchain (cargo, rustc, clang, SDL3, pkg-config, libGL, ast-grep, cargo-audit, plus Wayland on Linux) and sets `CC`/`CXX` and `LD_LIBRARY_PATH`. This is the source of truth for the build environment: prefer it over a system Rust/SDL3 install.

- **Enter the shell:** `nix develop`, or just `cd` into the repo if you use direnv (`.envrc` runs `use flake`; run `direnv allow` once).
- **Run one command without entering:** `nix develop -c cargo test` (etc.).
- **`nix-shell` still works** — `shell.nix` is a flake-compat shim that re-exports the same dev shell for anyone without flakes enabled.
- **Bump pinned deps:** `nix flake update` (rewrites `flake.lock`); commit the lockfile. Don't hand-edit a nixpkgs URL/sha — the input tracks the `nixos-unstable` branch precisely so this command can move it.
- **The rustc pin is mirrored in CI.** `.github/workflows/ci.yml` pins `dtolnay/rust-toolchain` to the version the flake provides, so that "clippy is clean locally" and "clippy is clean in CI" mean the same thing. After `nix flake update`, run `nix develop -c rustc --version` and update that pin to match in the same commit.
- `nix develop -c …` prints `warning: Git tree '…' is dirty` to **stderr** when the tree has uncommitted changes — strip with `2>/dev/null`, not a `grep` filter.

### Dependency Updates

Three surfaces, updated on different cadences. `Cargo.lock` and `flake.lock` are both committed.

| Surface | Bumped with | Cadence |
|---|---|---|
| Lockfile (semver-compatible) | `cargo update` | Monthly |
| Manifest requirements (majors) | edit the member `Cargo.toml` by hand | Quarterly, one crate per commit |
| Toolchain and system libs | `nix flake update` | Quarterly, with the CI pin |

- Use plain `cargo update`, **not** `cargo update --workspace`: the `--workspace` form only re-locks the path dependencies and silently reports "Locking 0 packages" while every registry crate stays put.
- `cargo update --dry-run` previews the lockfile pass; add `--verbose` to also list the crates held back by a major-version requirement.
- Never batch major bumps. One crate per commit is what makes a golden-frame diff or a bench regression attributable.
- **Run the ROM-gated suites after any bump.** They are the only checks that would notice a dependency changing what a machine draws or whether it boots, and CI can never run them (arcade ROMs are not redistributable):

  ```bash
  PHOSPHOR_ROMS=~/ws/mame-runtime/roms nix develop -c cargo test -p phosphor-harness
  ```

- Re-run `cargo run --release -p phosphor-bench -- --roms …` around a bump that touches the hot path; `[profile.release]` leans on fat LTO and one codegen unit, so a dependency can move throughput.
- `nix develop -c cargo audit` checks `Cargo.lock` against the RustSec advisory database. CI runs it on pushes to `main` and on the Monday cron, but not on pull requests — an advisory lands on someone else's schedule and has no business failing an unrelated PR. `unmaintained` notices are warnings and do not fail the run.
- Most of the tree is inert for an offline emulator. The dependencies where staleness is a real risk rather than housekeeping are `zip` and `flate2`, which parse ROM archives from wherever the user got them.

### SDL3 Dependency

- The Nix dev shell provides SDL3. Outside Nix, `phosphor-frontend` requires it via `brew install sdl3`.
- `.cargo/config.toml` sets the Homebrew library path for aarch64-apple-darwin automatically
- Core and machines crates have no external C dependencies (only Rust crates)

### Testing Requirements

- Every new instruction must have integration tests
- Test both A and B register variants where applicable
- Include edge cases: zero, overflow, sign boundary (0x7F/0x80), carry propagation
- Use each CPU's flag enum in assertions (e.g. `CcFlag::X as u8` for M68xx), never raw hex values

#### Registry-driven suites

Some tests iterate `registry::all()`, so a newly registered machine is covered without editing them — don't add a per-machine row where one of these already applies. Each carries a `the_registry_is_not_empty` guard so the file can't pass vacuously.

- `machines/tests/input_contract_test.rs` — the static control table on `MachineEntry`
- `machines/tests/machine_contract_test.rs` — identity, display geometry, frame rate, DIP tables, and that `run_frame`/`reset` don't panic, on a live machine built with `MachineEntry::create_bare` (no ROMs; see `RomSet::blank`)
- `machines/tests/save_state_tests.rs` — save/load round trip, ROM-less
- `harness/tests/boot_check_test.rs`, `harness/tests/save_state_rom_test.rs` — the same ground on machines booted from real ROMs. ROM-gated: they skip without `PHOSPHOR_ROMS` (or `~/ws/mame-runtime/roms`), and skip per machine for a ROM set the collection can't supply. Run them after any change that could affect boot; CI cannot.

The registry sweeps in `golden_frame_test` and `audio_sanity_test` run one machine per core via `harness/tests/common/map_parallel`, which returns results in registry order so failure lists stay diffable between runs. `PHOSPHOR_TEST_THREADS=1` forces either back to sequential for bisecting. When adding a suite that sweeps the registry, reach for that helper rather than a bare `for` loop.

#### Golden frames

`harness/tests/golden_frame_test.rs` pins what each machine *draws*: a SHA-256 of the oriented RGB frame at a fixed frame count (plus the vector display list for the vector games), with the pins committed as data in `harness/tests/golden/frames.toml` and a reference PNG per machine beside them.

```bash
cargo test -p phosphor-harness --test golden_frame_test                        # compare (ROM-gated)
PHOSPHOR_GOLDEN_ONLY=galaga cargo test -p phosphor-harness --test golden_frame_test
PHOSPHOR_GOLDEN_UPDATE=1 cargo test -p phosphor-harness --test golden_frame_test  # recapture
```

- Run it after any rendering, palette, video-timing or CPU change. It is the only test that would notice a machine drawing the wrong picture.
- Its commonest use is the null result: a byte-identical frame is how a bus, clock or CPU refactor shows it moved no picture. That is only evidence where the change could have reached video, so say which it is. The review behind this is at the end of `docs/designs/frame-regression.md`.
- A failure writes the actual frame to `harness/tests/golden/actual/` and prints a `disasm imgdiff` command; **look at the image** before recapturing.
- Recapture only for an intended change, and review the resulting PNG diff — a refreshed hash with a wrong picture is worse than no test.
- Adding a machine to the registry fails `frames_toml_covers_every_registered_machine` until it has a pin, or an `[[unpinned]]` entry saying why a frame can't be captured.

**When a hash changes, validate the assumption before you recapture.** From the 2026-08-27 review, where the third and fourth of these were nearly got wrong.

- **Name the mechanism first.** Point at the commit, the changed constant, or the code path that moved the picture. "Can I point at the part?" A recapture with no named cause is a regression being pinned, and the hash cannot tell an intended renderer change from a broken one.
- **Explain the whole set, not the first machine.** Count what moved against what did not: "7 of 39, and all 7 are exactly the machines carrying a `vectors` pin" localises the cause, "some frames changed" does not. One machine you cannot account for is the finding, not noise.
- **A changed file is not a changed picture.** Update mode rewrites all 39 reference PNGs, so `git status` includes files whose pixels are identical and whose encoding merely changed with the `png` crate. `frames.toml` says which hashes actually moved; `disasm imgdiff --threshold 0` proves content did or did not.
- **Judge colour and geometry from a crop at full scale.** A downscaled preview of that session's Star Wars capture showed a hue change that was not there; cropping the header from both images at full scale showed the colours identical.
- **Rewrite `shows` when the picture changes**, and check the old prose for claims the new frame refutes. Tempest's said the picture was 90 degrees off for two days after that was fixed.
- **A timing fix usually moves the picture by moving the machine**, not by changing what the board draws: a different point in a colour cycle, a different attract screen. Say which it is in the commit, because the hash cannot.

### CPU Validation

```bash
# Self-validation
cargo test -p phosphor-cpu-validation

# Cross-validation (against reference emulators)
cd cross-validation && make
./bin/validate_m6809 ../cpu-validation/test_data/m6809/*.json
./bin/validate_m6800 ../cpu-validation/test_data/m6800/*.json
./bin/validate_i8035 ../cpu-validation/test_data/i8035/*.json
./bin/validate_mb88xx ../cpu-validation/test_data/mb88xx/*.json
```

- If cross-validation differs from datasheet for timings, use the datasheet values
- Any changes to the CPUs must run the cross-validation script

### Issue Tracking (beads)

Local issues are tracked with `br` (beads). They live in `.beads/` and are committed to git.

```bash
RUST_LOG=error br list                          # Show open issues (RUST_LOG=error quiets log noise)
br ready --json                                 # Actionable issues (not blocked/deferred)
br show <id>                                     # Issue details
br create "Title" -p 2 --type bug               # Create (types: epic, feature, task, bug, chore)
br update <id> --status in_progress             # Claim work
br update <id> --type epic                      # Retype (e.g. a container filed as a feature)
br close <id> --reason "explanation"            # Close with a descriptive reason
br epic status                                  # Open epics with child-completion rollups
br sync --flush-only                            # Export to issues.jsonl for committing
```

- Priority: 0 = critical … 4 = backlog. Statuses: `open`, `in_progress`, `deferred`, `closed`.
- An issue that exists to hold child work is `--type epic`, not `feature`. `br epic status` keys off the type, so an epic filed as a feature is invisible to it and its progress is never rolled up.
- **`br` does not validate the type string.** A typo silently creates a new type rather than failing, which is how `test`, `refactor` and `docs` ended up in the history as one-off types. Use one of the five above.
- `br` never auto-commits — run `br sync --flush-only`, then commit `.beads/` yourself.
- Check `br ready --json` at the start of a session to see what's actionable.

### Diagnostics and Logging

Runtime diagnostics go through the `log` facade, not `eprintln!`. `log` and
`env_logger` are pinned in `[workspace.dependencies]`; a crate opts in with
`log.workspace = true`, and **only a binary** may add `env_logger` and install a
subscriber.

- `error!`: an operation the user asked for did not happen.
- `warn!`: degraded, but emulation carries on (no audio device, a GL stage that
  fell back, a config file that would not parse).
- `info!`: confirmation of a user action. Shown by default in the frontend.
- `debug!`: internal state a developer would want. Off by default.
- `trace!`: per-frame or hotter. The workspace sets `release_max_level_debug`,
  so `trace!` is compiled out of release builds at the call site and leaves
  nothing for the hot loop to branch on. Anything per-cycle or per-instruction
  belongs at this level and no higher.

Guard a record whose *arguments* cost something with `log::log_enabled!` rather
than relying on the level check inside the macro, which happens after the
arguments are evaluated.

Three things deliberately stay on `eprintln!`, and a conversion should not
sweep them up:

- **Fatal usage errors** in a `main` that then exits (an unknown machine, a
  missing ROM path). These are the program's usage output rather than
  diagnostics: they must not be suppressible by `RUST_LOG`, and they read as
  prose rather than as a record.
- **A warning that invalidates the tool's own output**, such as
  `phosphor-bench`'s debug-build notice. A `RUST_LOG=error` that silenced it
  would leave a wrong number presented as a right one.
- **Tests and examples.** `cargo test` already captures `eprintln!` per test and
  replays it only for the test that failed, which is better than anything a
  global subscriber gives you. ROM-gated skip messages in particular must print
  without a logger being initialized.

The split between stdout and stderr in the CLI tools is also deliberate: results
that a script might parse go to stdout via `println!`, and everything about the
run goes to stderr. Logging does not change that; it only replaces the stderr
half where the message is a diagnostic.

### Writing Style

Applies to everything written here: code comments, doc comments, Markdown under
`docs/`, commit messages, and beads issue titles, descriptions and close reasons.

- **No em dashes.** Not `—`, and not `--` standing in for one. Use a colon when
  the second half explains the first, a semicolon when the halves are
  independent, parentheses for an aside, or two sentences. En dashes stay where
  they mean a range (`0x0000–0x03FF`, `pp15-16`).
- **American spelling**, without exception: color, behavior, modeled, modeling,
  center, analog, catalog, normalize, localize.
- **Do not retrofit either rule into already-committed text.** A commit that
  rewrites prose to fix a dash is noise in the blame, and the rules exist to
  govern what gets added from here on. Fix them only in lines a change is
  already touching for another reason.

Both rules are easy to break while writing at length, and easiest to break in
exactly the places that matter most: a long doc comment, a commit body, an issue
close reason. Check the diff before committing rather than trusting the draft.
Two passes over the added lines catch both:

```bash
git add -A -N   # or a NEW FILE is invisible to both passes below
sak git diff | sak fs grep '^\+.*—' -
sak git diff | sak fs grep -i '^\+.*(behaviour|colour|favour|flavour|honour|labour|neighbour|rumour|humour|armour|vapour|odour|centre|metre|litre|fibre|calibre|lustre|spectre|theatre|labell|modell|travell|cancell|signall|levell|totall|fuell|marvell|normalis|initialis|optimis|recognis|utilis|localis|summaris|standardis|prioritis|minimis|maximis|synchronis|serialis|sanitis|organis[ei]|analys(e|ing)|emphasis(e|ing)|defence|offence|pretence|licence|practise|analogue|grey|whilst|amongst|sceptic)' -
```

That second pattern is long because it covers the *rules* that produce British
spellings rather than a handful of remembered words: `-our` for `-or`, `-re` for
`-er`, a doubled `l` before a suffix, `-ise`/`-isation` for `-ize`/`-ization`,
and `-ce` for `-se` in nouns. A short list only catches what somebody already
noticed, which is how `labelling` went through a check that was watching
`modelled`.

The words that actually slip in emulator prose are `modelled`, `modelling`,
`behaviour`, `centre` and `labelling`, and the whole `-ise` family in longer
prose.

Three notes on the pattern, so it is maintained rather than replaced:

- The awkward `analys(e|ing)`, `emphasis(e|ing)` and `organis[ei]` spellings are
  deliberate. Their bare stems are substrings of `analysis`, `emphasis` and
  `organism`, which are correct everywhere and would report on every commit
  until somebody deleted the whole check.
- `catalogue`, `programme` and `dialogue` are **not** in it. The first two are
  already load-bearing in this repo (`every_registered_machine_is_catalogued`, a
  beads issue id), and all three are defensible in American English, so flagging
  them would cost more than it caught.
- Run it **before each commit**, not once over a batch. It reads added lines
  only, so a stale run says nothing about what you just wrote.
- The `git add -A -N` is not optional. `git diff` does not show untracked files
  at all, so a whole new doc goes through both passes untouched and reports
  clean. That is how `levelling` reached a committed
  `docs/schematics/toobin-audio-output.md` in the same session that widened this
  list to catch it.
- **Do not append anything to these two lines, and do not redirect their
  stderr.** A check that prints nothing is indistinguishable from a check that
  passed. Piping the result through a stage that rejects its arguments (`sak fs
  cut -c` is not a thing) under a `2>/dev/null` produces a confident, silent,
  permanent all-clear.

### Commit Style

- Prefix: `feat:`, `fix:`, `refactor:`, `test:`, `docs:`
- Summary line under 80 chars with counts where relevant
- Write the summary in the imperative mood and keep it near 50 chars, so `git log --oneline` shows it whole
- Wrap the body at 72 columns
- Body: each logical change on its own `-` bullet
- Summarize what was added/changed and why, not just file names

### Design Priorities

1. **Correctness** - Cycle-accurate hardware matching
2. **Clarity** - Educational, maintainable code
3. **Performance** - Fast enough for real-time

### README

- Update CPU-specific READMEs when adding instructions or changing opcode
  counts, **and the root README's CPU list in the same commit**. Those two
  drifted apart once already: the root said 266 and 192 opcodes for the M6809
  and M6800 where the per-CPU READMEs said 285 and 197, because the root had
  been given the validated-vector count instead of the implemented-opcode count.
- The root README's machine list is **curated, not exhaustive**, and the
  registry is the authority. It fell seven machines behind once. Do not try to
  keep it complete; keep it representative, and leave
  `disasm machines` as the answer to "what is supported".
- The test-count badge is a hardcoded number that nothing updates. It read 3076
  against an actual 5258 for long enough that nobody noticed. If it is wrong
  again, either fix it or delete it; a number that cannot self-update is a
  liability.

This section used to open with "keep roadmap checkboxes current". There are no
checkboxes in the README or anywhere under `docs/`, and there have not been for
as long as the file records. An instruction pointing at something that does not
exist trains the reader to skim the rest, so it is gone rather than restated.
