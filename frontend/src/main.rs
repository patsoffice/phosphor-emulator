use clap::Parser;
use phosphor_core::core::display::DisplaySettings;
use phosphor_machines::registry;

mod audio;
mod config;
mod console_ui;
mod crt_gl;
mod debug_attach;
mod debug_ui;
mod egui_sdl3;
mod emulator;
mod evdev_mice;
mod gfxview;
mod gl_util;
mod headless;
mod host_keys;
mod input;
mod logging;
mod movie;
mod overlay;
mod profile;
mod screen_overlay;
mod screenshot;
mod session;
mod settings_ui;
mod state;
mod vector_gl;
mod video;

#[derive(Parser)]
#[command(name = "phosphor", about = "Cycle-accurate arcade machine emulator")]
struct Cli {
    /// Machine to emulate (e.g., joust, pacman, robotron)
    machine: Option<String>,

    /// Path to ROM file or directory (overrides config.toml rom_path)
    rom_path: Option<String>,

    /// ROM revision to boot: a set name from this machine's declared revisions
    /// (see `phosphor <machine> --list`). Defaults to the first declared
    /// revision. One launch only; most revisions share one NVRAM file.
    #[arg(long, value_name = "NAME")]
    rom_set: Option<String>,

    /// Boot without CRC32 verification, for modified or development-build
    /// ROMs (sizes are still enforced), and replay movies recorded against
    /// other ROM dumps of the same machine. Same effect as the script
    /// runner's `--no-verify`.
    #[arg(long)]
    no_verify: bool,

    /// Window scale factor
    #[arg(long)]
    scale: Option<u32>,

    /// Start in desktop fullscreen (overrides config; default is windowed)
    #[arg(long)]
    fullscreen: bool,

    /// Start with debug UI visible
    #[arg(long)]
    debug: bool,

    /// Start with frame profiler visible
    #[arg(long)]
    profile: bool,

    /// Disable automatic mouse grab for analog input
    #[arg(long)]
    no_mouse_grab: bool,

    /// List available machines and exit
    #[arg(long, short)]
    list: bool,

    /// Run with no window: capture OUT.png (final frame) + OUT.wav (audio),
    /// then exit. For screenshots, audio capture, and machine bring-up.
    #[arg(long)]
    headless: bool,

    /// Frames to run in --headless mode. Defaults to the movie's length when
    /// --movie is given, otherwise 600 (≈ 10 s).
    #[arg(long)]
    frames: Option<u32>,

    /// Output path prefix for --headless captures (writes OUT.png/.wav).
    #[arg(long, default_value = "/tmp/phosphor_capture")]
    out: String,

    /// Record live gameplay audio to this WAV file (mono 16-bit PCM), written on
    /// exit. Works during normal interactive play, unlike --headless.
    #[arg(long, value_name = "PATH")]
    record_wav: Option<String>,

    /// Record this session to an input movie (`.phmi`) at PATH.
    ///
    /// Arms from power-on before the first frame and writes the file when you
    /// quit, so a whole session needs no keypress but the one that closes the
    /// window. The `Shift+F12` hotkey does the same thing mid-session and stops
    /// on a second press; this exists because a session you meant to record
    /// from the start should not depend on catching it, and because that hotkey
    /// does not currently arrive on macOS (phosphor-emulator-jg18.3).
    ///
    /// Replay with `--movie`, or `disasm replay` / `disasm movie check`.
    #[arg(long, value_name = "PATH", conflicts_with = "movie")]
    record: Option<std::path::PathBuf>,

    /// Replay a recorded input movie (`.phmi`) instead of taking live input.
    ///
    /// Resets to power-on and plays the session back in the window, with sound
    /// and the debugger available, so a bug that only appears behind a coin and
    /// three minutes of play can be reached and then inspected. Live game input
    /// is ignored while a movie plays.
    ///
    /// Combines with --headless to capture that session's picture and audio to
    /// a file rather than watching it.
    #[arg(long, value_name = "PATH")]
    movie: Option<std::path::PathBuf>,

    /// Serve debugger tool calls on a local Unix-domain socket at PATH, so
    /// an agent can drive and inspect this window's machine through
    /// `phosphor-mcp --attach PATH` while you watch.
    ///
    /// Every frame then runs through the debugger engine and everything you
    /// do to the machine is logged into its history, from power-on, so the
    /// agent's `run_to_frame` stays exact. The debugger's instruction and
    /// cycle steps are off while it is on; pause and frame advance work.
    #[arg(long, value_name = "PATH")]
    debug_socket: Option<std::path::PathBuf>,

    /// An ELF file for the debug socket's symbols and source lines
    /// (repeatable), as `open {elf}` takes them headless.
    #[arg(long, value_name = "PATH", requires = "debug_socket")]
    debug_elf: Vec<std::path::PathBuf>,

    /// Open the interactive GFX viewer (charset/sprite ROM sheets) instead of
    /// running the machine. Cycle regions with ←/→, zoom with +/-, 0 to fit.
    #[arg(long)]
    gfxview: bool,

    /// Region to open first in --gfxview (default: the first registered region).
    #[arg(long, value_name = "NAME")]
    gfx_region: Option<String>,
}

/// Render one machine's declared ROM revisions: default first and marked, with
/// alias names and any NVRAM group that differs from the machine name. Every
/// set name printed here is a valid `--rom-set` value.
fn list_revisions(entry: &phosphor_machines::registry::MachineEntry) -> String {
    let mut out = format!("{} ROM sets (default first):\n", entry.name);
    for (i, rev) in entry.revisions.iter().enumerate() {
        out.push_str(&format!("  {}", rev.set()));
        let mut notes = Vec::new();
        if i == 0 {
            notes.push("default".to_string());
        }
        if !rev.aliases().is_empty() {
            notes.push(format!("aliases: {}", rev.aliases().join(", ")));
        }
        if let Some(group) = rev.nvram_group {
            notes.push(format!("nvram: {group}"));
        }
        if !notes.is_empty() {
            out.push_str(&format!(" ({})", notes.join("; ")));
        }
        out.push('\n');
    }
    out
}

/// Boot `entry` from `rom_path`, skipping CRC32 verification when `no_verify`
/// holds (sizes are still enforced). Both the initial boot and the debug
/// socket's cold-boot rebuild go through here so the flag covers the whole
/// session.
fn boot_resolve(
    entry: &'static phosphor_machines::registry::MachineEntry,
    rom_path: &str,
    rom_set: Option<&str>,
    no_verify: bool,
) -> Result<phosphor_harness::Resolved, String> {
    if no_verify {
        phosphor_harness::resolve_lenient(entry, rom_path, rom_set)
    } else {
        phosphor_harness::resolve(entry, rom_path, rom_set)
    }
}

fn main() {
    let cli = Cli::parse();
    // Before config::load(), which warns through the logger on a bad file.
    logging::init();
    let config = config::load();

    // `phosphor --list` names the machines; `phosphor <machine> --list` names
    // that machine's ROM revisions, which is what `--rom-set` chooses from.
    if cli.list {
        if let Some(machine_name) = &cli.machine {
            let entry = registry::find(machine_name).unwrap_or_else(|| {
                eprintln!("Unknown machine: {machine_name}");
                std::process::exit(1);
            });
            print!("{}", list_revisions(entry));
        } else {
            for entry in registry::all() {
                println!("{}", entry.name);
            }
        }
        return;
    }

    let Some(machine_name) = cli.machine else {
        Cli::parse_from(["phosphor", "--help"]);
        unreachable!();
    };

    let entry = registry::find(&machine_name).unwrap_or_else(|| {
        let names: Vec<_> = registry::all().iter().map(|e| e.name).collect();
        eprintln!("Unknown machine: {machine_name}");
        eprintln!("Available: {}", names.join(", "));
        std::process::exit(1);
    });

    // Load persisted state up front so per-game config overrides can feed into
    // resolution. Per-game settings are keyed by the machine's registry/CLI
    // name; clone the resolved entry so later mutable use of `state` is clear.
    let mut state = state::load();
    let per_game = state.machine(&machine_name).cloned().unwrap_or_default();

    // Resolution order for every config field: CLI arg > per-game override >
    // global config.toml > built-in default.
    let rom_path = cli
        .rom_path
        .or(per_game.rom_path.clone())
        .or(config.rom_path.clone())
        .unwrap_or_else(|| {
            eprintln!("ROM path required. Either:");
            eprintln!("  phosphor {machine_name} /path/to/roms");
            if let Some(dir) = config::config_dir() {
                eprintln!("  or set rom_path in {}", dir.join("config.toml").display());
            }
            std::process::exit(1);
        });

    // Bring SDL up before the machine exists, so the audio device can be asked
    // what output rate it will grant. Every sound chip resamples to that rate
    // and reads it when it constructs, so it has to be settled first — see
    // `phosphor_core::audio::set_host_sample_rate`. Headless capture never
    // touches SDL, and keeps the default rate.
    let sdl_context = (!cli.headless).then(|| {
        let sdl = emulator::init_sdl();
        match sdl.audio() {
            Ok(sdl_audio) => {
                let rate = audio::granted_output_rate(
                    &sdl_audio,
                    phosphor_core::audio::DEFAULT_HOST_SAMPLE_RATE,
                );
                phosphor_core::audio::set_host_sample_rate(rate);
            }
            // No audio device (headless CI, no sound card). Video still works;
            // the machine keeps the default rate and its samples go nowhere.
            Err(e) => log::warn!("no audio device ({e}); running without sound"),
        }
        sdl
    });

    // Surface the most common failure, a ROM path that doesn't exist on disk,
    // with a clear, dedicated message before resolving. Without this, a missing
    // directory only shows up as a generic error buried under cargo's own
    // output, which is easy to miss.
    if !std::path::Path::new(&rom_path).exists() {
        eprintln!("ROM path not found: {rom_path}");
        eprintln!(
            "  Expected a ROM directory or .zip for '{}' here.",
            entry.name
        );
        eprintln!(
            "  Pass a path explicitly:  phosphor {} /path/to/roms",
            entry.name
        );
        if let Some(dir) = config::config_dir() {
            eprintln!("  or fix rom_path in {}", dir.join("config.toml").display());
        }
        std::process::exit(1);
    }

    // A replay boots what the recording booted. With --movie and no explicit
    // --rom-set, the set comes from the movie (its recorded set, or v2 digest
    // inference) rather than the default, so a movie recorded on another
    // revision replays instead of failing its digest check at bind time.
    let movie_boot_set: Option<String> = match &cli.movie {
        None => None,
        Some(path) => {
            let bytes = std::fs::read(path).unwrap_or_else(|e| {
                eprintln!("reading movie {}: {e}", path.display());
                std::process::exit(1);
            });
            let movie = phosphor_harness::Movie::decode(&bytes).unwrap_or_else(|e| {
                eprintln!("reading movie {}: {e}", path.display());
                std::process::exit(1);
            });
            if movie.header.machine != machine_name {
                eprintln!(
                    "movie {} was recorded for '{}', not '{machine_name}'",
                    path.display(),
                    movie.header.machine
                );
                std::process::exit(1);
            }
            if let Some(set) = &cli.rom_set
                && let Err(e) = phosphor_harness::check_movie_rom_set(&machine_name, set, &movie)
            {
                eprintln!("movie {}: {e}", path.display());
                std::process::exit(1);
            }
            match phosphor_harness::movie_boot_set(&machine_name, &rom_path, &movie) {
                Ok(set) => set,
                Err(e) => {
                    eprintln!("movie {}: {e}", path.display());
                    std::process::exit(1);
                }
            }
        }
    };
    let rom_set_choice = cli.rom_set.clone().or(movie_boot_set);

    let resolved = match boot_resolve(entry, &rom_path, rom_set_choice.as_deref(), cli.no_verify) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Could not load {machine_name} from {rom_path}: {e}");
            // The explicit-choice error already names the set and the path;
            // only the default-order failure needs the tried list restated.
            if rom_set_choice.is_none() {
                eprintln!(
                    "  Tried ROM set names: {}",
                    entry.archive_names().join(", ")
                );
            }
            std::process::exit(1);
        }
    };
    let mut machine = resolved.machine;
    let rom_digest = resolved.source.digest;
    let nvram_group = resolved.source.nvram_group();
    let booted_set = resolved.source.set();
    let default_set = entry.default_revision().set();

    // GFX viewer: display the machine's decoded charset/sprite sheets.
    if cli.gfxview {
        // Boot the machine briefly first. Machines with a color-PROM palette are
        // already colored at ROM-load, but many (DECO BurgerTime, MCR, Gottlieb,
        // Atari raster) build their palette from palette RAM the game only writes
        // once running — un-booted, that RAM is at its power-on state (e.g.
        // BurgerTime's inverted format decodes zeroed RAM to all-white). Running
        // a couple seconds of attract-mode frames populates it; PROM machines are
        // unaffected.
        const GFXVIEW_BOOT_FRAMES: u32 = 180;
        machine.reset();
        for _ in 0..GFXVIEW_BOOT_FRAMES {
            machine.run_frame();
        }
        if let Err(e) = gfxview::run(&machine_name, machine.as_ref(), cli.gfx_region.as_deref()) {
            eprintln!("gfxview: {e}");
            std::process::exit(1);
        }
        return;
    }

    // Load battery-backed NVRAM from disk (if available)
    let nvram_path = nvram_path_for(&config, per_game.nvram_path.as_deref(), nvram_group);
    // A renamed machine adopts the NVRAM filed under a former name, except
    // names still live as NVRAM stems: the prototype's file stays its own.
    let live_stems: Vec<&str> = entry
        .revisions
        .iter()
        .map(|r| r.nvram_group.unwrap_or(entry.name))
        .collect();
    if let Some((_, old)) = former_file_to_adopt(&nvram_path, entry.former_names, &live_stems)
        && std::fs::copy(&old, &nvram_path).is_ok()
    {
        log::info!("adopted NVRAM from {}", old.display());
    }
    if let Ok(data) = std::fs::read(&nvram_path) {
        machine.load_nvram(&data);
    }

    // Confirm a pinned boot: which set booted and which NVRAM file it uses.
    // Default boots stay quiet; the fallback warn covers surprises.
    if rom_set_choice.is_some() {
        log::info!(
            "'{}' booted from ROM set '{}' (NVRAM {})",
            entry.name,
            resolved.source.set(),
            nvram_path.display()
        );
    }

    let (native_w, native_h) = machine.display_size();
    // Size the auto-scale off the on-screen presentation (aspect-corrected,
    // rotation-swapped), not the raw native raster, so the longest *visible*
    // axis stays under the cap.
    let rotated = machine.orientation().swaps_axes();
    let (pres_w, pres_h, _) =
        emulator::presentation(native_w, native_h, machine.display_aspect(), rotated);
    let scale = cli
        .scale
        .or(per_game.scale)
        .or(config.scale)
        .unwrap_or_else(|| auto_scale(pres_w, pres_h));

    // CLI --fullscreen forces it on; otherwise fall back through per-game then
    // global config, defaulting to windowed.
    let fullscreen = cli.fullscreen || per_game.fullscreen.or(config.fullscreen).unwrap_or(false);

    let save_path = save_path_for(&config, per_game.save_path.as_deref(), &machine_name);
    // A renamed machine adopts the save filed under a former name,
    // retargeting its machine id; a file that will not retarget (foreign,
    // corrupt) is left behind with a warning, never copied as-is. When the
    // former name is one of the machine's revision sets, an untagged save is
    // tagged with it, so an old mhavoc2 save refuses on mhavoc instead of
    // loading anywhere.
    if let Some((old_stem, old)) = former_file_to_adopt(&save_path, entry.former_names, &[]) {
        let set_revision = (entry.revisions.len() > 1 && entry.find_revision(old_stem).is_some())
            .then_some(old_stem);
        match std::fs::read(&old).ok().and_then(|bytes| {
            phosphor_core::core::save_state::retarget_save_machine_id(
                &bytes,
                old_stem,
                &machine_name,
                set_revision,
            )
            .ok()
        }) {
            Some(retargeted) => {
                if std::fs::write(&save_path, retargeted).is_ok() {
                    log::info!("adopted save from {}", old.display());
                }
            }
            None => log::warn!(
                "ignoring {}: not a loadable save from '{old_stem}'",
                old.display()
            ),
        }
    }
    let screenshot_dir = screenshot_dir();

    // Build input bindings from machine defaults, then overlay any persisted
    // per-machine overrides (only machines with typed controls participate).
    let mut bindings = input::build_bindings(machine.as_ref());
    let has_typed_controls = !machine.input_controls().is_empty();
    if has_typed_controls && !per_game.input_bindings.is_empty() {
        bindings.apply_overrides(machine.input_controls(), &per_game.input_bindings);
    }

    // Snapshot the machine's power-on DIP bytes, then overlay any persisted
    // overrides for the booted revision. Applied before reset() so that
    // OnReset options latch when the machine powers on.
    let has_dip = !machine.dip_banks().is_empty();
    let dip_defaults: Vec<u8> = (0..machine.dip_banks().len())
        .map(|i| machine.dip_bank_value(i))
        .collect();
    let dips = per_game.dips_for(booted_set, default_set);
    if has_dip && !dips.is_empty() {
        for (bank, &byte) in dips.iter().enumerate() {
            machine.set_dip_bank_value(bank, byte);
        }
    } else if has_dip && per_game.dips_cover_other_sets_only(booted_set, default_set) {
        // Saved DIP settings exist, but for other revisions: say so, or the
        // power-on defaults this boot keeps look like lost settings.
        log::warn!(
            "'{}' has no saved DIP settings for '{}'; using power-on defaults",
            entry.name,
            booted_set
        );
    }

    // Display knobs resolve the way the paths above do: the measured figures
    // first, then any global preference, then this game's own. Set before the
    // first frame so the picture opens the way it was left.
    let display_base = config.display.apply_to(DisplaySettings::MEASURED);
    phosphor_core::core::display::set_display_settings(per_game.display.apply_to(display_base));

    machine.reset();

    // Headless capture short-circuits the SDL main loop entirely. It takes the
    // movie too: replaying one is the only way to capture audio from anything
    // past attract mode.
    // Recording needs live input to record, which headless has none of. Fail
    // rather than run for minutes and write an empty movie.
    if cli.headless && cli.record.is_some() {
        eprintln!("--record needs live input; it cannot be combined with --headless");
        std::process::exit(2);
    }
    // The socket is served from the window's loop; headless, phosphor-mcp
    // drives a machine of its own and needs no frontend.
    if cli.headless && cli.debug_socket.is_some() {
        eprintln!("--debug-socket needs the window; headless, run phosphor-mcp instead");
        std::process::exit(2);
    }

    if cli.headless {
        headless::run(
            machine.as_mut(),
            cli.frames,
            &cli.out,
            cli.movie.as_deref(),
            &machine_name,
            rom_digest,
            cli.no_verify,
        );
        return;
    }

    machine = emulator::run(
        sdl_context.expect("SDL is initialized on every non-headless path"),
        machine,
        &mut bindings,
        scale,
        fullscreen,
        &save_path,
        &screenshot_dir,
        &movie_dir(),
        rom_digest,
        resolved.source.set(),
        &machine_name,
        cli.debug,
        cli.profile,
        cli.no_mouse_grab,
        cli.record_wav.as_deref(),
        cli.movie.as_deref(),
        cli.no_verify,
        cli.record.as_deref(),
        // Owned and thread-safe, so the debug socket's engine can keep it as
        // its cold boot.
        {
            let (rom_path, rom_set, name, no_verify) = (
                rom_path.clone(),
                rom_set_choice.clone(),
                machine_name.clone(),
                cli.no_verify,
            );
            std::sync::Arc::new(move || {
                boot_resolve(entry, &rom_path, rom_set.as_deref(), no_verify)
                    .map(|r| r.machine)
                    .unwrap_or_else(|e| {
                        eprintln!("Could not rebuild {name} from {rom_path}: {e}");
                        std::process::exit(1);
                    })
            })
        },
        cli.debug_socket.map(|socket| debug_attach::DebugOptions {
            socket,
            elfs: cli.debug_elf.clone(),
        }),
        &mut state,
    );

    // Rebuild this machine's settings entry. Start from the loaded overrides so
    // any per-game config overrides (scale/paths) are preserved, then refresh
    // the runtime-mutated DIP/binding diffs.
    let mut settings = per_game;

    // Persist input bindings only when they differ from the machine defaults
    // (keeps state.toml free of redundant default entries).
    if has_typed_controls {
        let controls = machine.input_controls();
        let current = bindings.to_serialized(controls);
        let default = input::build_bindings(machine.as_ref()).to_serialized(controls);
        settings.input_bindings = if input::bindings_eq(&current, &default) {
            Vec::new()
        } else {
            current
        };
    }

    // Persist DIP bytes against the booted revision, dropping them when they
    // match the machine's power-on defaults (keeps state.toml free of
    // redundant entries).
    if has_dip {
        let current: Vec<u8> = (0..machine.dip_banks().len())
            .map(|i| machine.dip_bank_value(i))
            .collect();
        let dips = if current == dip_defaults {
            Vec::new()
        } else {
            current
        };
        settings.set_dips_for(booted_set, default_set, dips);
    }

    // Persist the display knobs against what they were resolved from, so a game
    // left at the global preference writes nothing of its own.
    settings.display = state::DisplayOverrides::diff(
        phosphor_core::core::display::display_settings(),
        display_base,
    );

    state.set_machine(&machine_name, settings);
    state::save(&state);

    // Save battery-backed NVRAM to disk on exit
    if let Some(data) = machine.save_nvram()
        && let Err(e) = std::fs::write(&nvram_path, data)
    {
        log::warn!("failed to save NVRAM: {e}");
    }
}

fn default_data_dir(subdir: &str) -> std::path::PathBuf {
    config::config_dir()
        .unwrap_or_else(|| std::path::PathBuf::from(".phosphor"))
        .join(subdir)
}

fn ensure_dir(dir: &std::path::Path) {
    std::fs::create_dir_all(dir).ok();
}

/// Resolve the save-state directory: per-game override > global config > default.
fn save_path_for(
    config: &config::Config,
    per_game: Option<&str>,
    machine_name: &str,
) -> std::path::PathBuf {
    let dir = per_game
        .map(std::path::PathBuf::from)
        .or_else(|| config.save_path.as_ref().map(std::path::PathBuf::from))
        .unwrap_or_else(|| default_data_dir("save"));
    ensure_dir(&dir);
    dir.join(format!("{machine_name}.sav"))
}

/// Sibling file to adopt for `new_path`: the first present `{old}.{ext}`
/// for a former name that is not a live stem, when `new_path` itself is
/// missing. Returns the former stem and its path. One-shot by construction:
/// once the caller copies the file over, the new path exists and this finds
/// nothing.
///
/// A new path whose own stem is a former name never adopts: that is a
/// revision-specific file reusing a dead name (the prototype's
/// `mhavocp.nvram`), already correctly named, and the other former names
/// are other revisions' files rather than its own past.
fn former_file_to_adopt<'a>(
    new_path: &std::path::Path,
    former_names: &[&'a str],
    live_stems: &[&str],
) -> Option<(&'a str, std::path::PathBuf)> {
    if new_path.exists() || former_names.is_empty() {
        return None;
    }
    if let Some(stem) = new_path.file_stem().and_then(|s| s.to_str())
        && former_names.contains(&stem)
    {
        return None;
    }
    let dir = new_path.parent()?;
    let ext = new_path.extension()?;
    for old in former_names {
        if live_stems.contains(old) {
            continue;
        }
        let candidate = dir.join(format!("{old}.{}", ext.to_string_lossy()));
        if candidate.exists() {
            return Some((*old, candidate));
        }
    }
    None
}

/// Resolve the NVRAM path: per-game override > global config > default for
/// the directory, and the booted revision's NVRAM group (usually the machine)
/// for the file.
fn nvram_path_for(
    config: &config::Config,
    per_game: Option<&str>,
    group: &str,
) -> std::path::PathBuf {
    let dir = per_game
        .map(std::path::PathBuf::from)
        .or_else(|| config.nvram_path.as_ref().map(std::path::PathBuf::from))
        .unwrap_or_else(|| default_data_dir("nvram"));
    ensure_dir(&dir);
    dir.join(format!("{group}.nvram"))
}

fn screenshot_dir() -> std::path::PathBuf {
    let dir = default_data_dir("screenshots");
    ensure_dir(&dir);
    dir
}

/// Where captured input movies are written. Created lazily by the capture
/// itself, so a session that never records leaves no directory behind.
fn movie_dir() -> std::path::PathBuf {
    default_data_dir("movies")
}

/// Pick the largest integer scale that keeps the window under 1200 pixels
/// on its longest axis (fits comfortably on most displays). Takes the on-screen
/// presentation size (aspect-corrected), not the native raster.
fn auto_scale(pres_w: u32, pres_h: u32) -> u32 {
    let longest = pres_w.max(pres_h);
    (1200 / longest).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    fn scratch() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "phosphor-adopt-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn adoption_picks_the_first_present_former_file() {
        let dir = scratch();
        std::fs::write(dir.join("mhavoc2.nvram"), [2]).unwrap();
        std::fs::write(dir.join("mhavoc.nvram"), [1]).unwrap();

        let found = former_file_to_adopt(
            &dir.join("majorhavoc.nvram"),
            &["mhavoc", "mhavoc2", "mhavocp"],
            &["majorhavoc", "mhavocp"],
        );
        assert_eq!(
            found,
            Some(("mhavoc", dir.join("mhavoc.nvram"))),
            "adoption order wins over directory order"
        );

        // The new file existing, a live stem, and an empty past each veto.
        std::fs::write(dir.join("majorhavoc.nvram"), [0]).unwrap();
        assert!(
            former_file_to_adopt(&dir.join("majorhavoc.nvram"), &["mhavoc"], &[]).is_none(),
            "an existing new file is never overwritten"
        );
        std::fs::remove_file(dir.join("majorhavoc.nvram")).unwrap();
        std::fs::remove_file(dir.join("mhavoc.nvram")).unwrap();
        std::fs::remove_file(dir.join("mhavoc2.nvram")).unwrap();
        std::fs::write(dir.join("mhavocp.nvram"), [3]).unwrap();
        assert!(
            former_file_to_adopt(
                &dir.join("majorhavoc.nvram"),
                &["mhavoc", "mhavoc2", "mhavocp"],
                &["majorhavoc", "mhavocp"],
            )
            .is_none(),
            "a name still live as an NVRAM stem is not adopted from"
        );
        assert!(
            former_file_to_adopt(&dir.join("majorhavoc.nvram"), &[], &[]).is_none(),
            "machines that never moved find nothing"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_revision_file_named_for_its_former_self_never_adopts() {
        // The prototype's NVRAM stem is mhavocp, itself a former name of the
        // folded machine. Its file is already correctly named; adopting
        // mhavoc.nvram into it would mix another revision's EEPROM in.
        let dir = scratch();
        std::fs::write(dir.join("mhavoc.nvram"), [1]).unwrap();
        std::fs::write(dir.join("mhavoc2.nvram"), [2]).unwrap();

        assert!(
            former_file_to_adopt(
                &dir.join("mhavocp.nvram"),
                &["mhavoc", "mhavoc2", "mhavocp"],
                &["majorhavoc", "mhavocp"],
            )
            .is_none(),
            "mhavocp.nvram must not adopt another revision's file"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The `--no-verify` wiring: a set with right names and sizes but wrong
    /// bytes must fail the strict boot with a checksum error and boot
    /// through `boot_resolve(..., no_verify = true)`.
    #[test]
    fn no_verify_boots_modified_roms_strict_rejects_them() {
        use phosphor_machines::atari::system1::marblemadness::{
            MARBLE_ALPHA_ROM, MARBLE_PROGRAM_ROM, MARBLE_PROM, MARBLE_SOUND_ROM, MARBLE_TILE_ROM,
        };

        let entry = phosphor_machines::registry::find("marblemadness")
            .expect("marblemadness is registered");
        let dir = scratch();
        // Same names and sizes as the dumps, wrong bytes throughout: what a
        // development-build ROM set looks like to the loader.
        for region in [
            &MARBLE_PROGRAM_ROM,
            &MARBLE_ALPHA_ROM,
            &MARBLE_TILE_ROM,
            &MARBLE_PROM,
            &MARBLE_SOUND_ROM,
        ] {
            for e in region.entries {
                std::fs::write(dir.join(e.name), vec![0xA5u8; e.size]).unwrap();
            }
        }

        let err = match boot_resolve(entry, dir.to_str().unwrap(), None, false) {
            Ok(_) => panic!("strict boot rejects modified bytes"),
            Err(e) => e,
        };
        assert!(
            err.contains("CRC32"),
            "the strict error names the checksum: {err}"
        );

        boot_resolve(entry, dir.to_str().unwrap(), None, true)
            .expect("lenient boot accepts modified bytes");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn no_verify_flag_parses_off_by_default() {
        let cli = Cli::try_parse_from(["phosphor", "marblemadness", "--no-verify"])
            .expect("--no-verify parses");
        assert!(cli.no_verify);
        let cli = Cli::try_parse_from(["phosphor", "marblemadness"]).expect("defaults parse");
        assert!(!cli.no_verify, "strict stays the default");
    }
}
