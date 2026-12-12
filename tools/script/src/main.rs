//! `phosphor-script` CLI — a headless Rhai script runner for phosphor machines.
//!
//! Reads Rhai source — from a `.rhai` file, inline via `-e`, or stdin via `-` —
//! builds the engine (see [`phosphor_script::rhai_api`]), optionally pre-binds a
//! machine handle `m` when `--machine` + a rompath are given, evaluates the
//! source, and returns an [`ExitCode`]. Output convention mirrors `disasm`: the
//! script's own `print`/`debug` and any result go to stdout; errors go to stderr
//! and exit non-zero.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use rhai::Scope;

use phosphor_script::{
    build_engine, open_machine, open_machine_lenient, open_machine_set, open_machine_set_lenient,
};

#[derive(Parser)]
#[command(
    name = "phosphor-script",
    about = "Run a Rhai script to drive and inspect a phosphor machine"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run Rhai source from a file, `-e <SOURCE>`, or `-` (stdin). With
    /// `--machine` + a rompath, the script gets a pre-bound machine handle `m`;
    /// otherwise it must call `open(...)` itself.
    Run {
        /// Inline script source, evaluated instead of reading a file.
        #[arg(short = 'e', long = "eval", value_name = "SOURCE")]
        eval: Option<String>,
        /// Machine to pre-open and bind as `m` (registry name).
        #[arg(long)]
        machine: Option<String>,
        /// ROM path (directory or `.zip`) for the pre-bound machine. Same as
        /// the positional form; use this when the positional would be ambiguous.
        #[arg(long = "rompath", value_name = "PATH")]
        rompath_flag: Option<String>,
        /// ROM revision for the pre-bound machine: a set name from its
        /// declared revisions. Defaults to the first declared revision.
        #[arg(long, value_name = "NAME")]
        rom_set: Option<String>,
        /// Boot the pre-bound machine without CRC32 verification, for
        /// modified or development-build ROMs (sizes are still enforced).
        /// Same effect as `open_lenient` for machines the script opens
        /// itself; without it every open verifies.
        #[arg(long)]
        no_verify: bool,
        /// An ELF file of the pre-bound machine's program, so its address
        /// arguments may be symbols (`"main"`, `"vblank_count+1"`) and
        /// `"file:line"`s. Repeatable. Same as `m.load_elf(...)`.
        #[arg(long, value_name = "PATH")]
        elf: Vec<PathBuf>,
        /// Without `-e`: `<script.rhai|-> [rompath]`. With `-e`: `[rompath]`.
        #[arg(value_name = "ARGS")]
        args: Vec<String>,
    },
    /// List registered machines (one per line), or one machine's ROM
    /// revisions when given a name — the same registry `run` boots from,
    /// so every name printed here is a valid `--machine` value.
    Machines {
        /// Machine to list revisions for (a registry name).
        #[arg(value_name = "NAME")]
        name: Option<String>,
    },
    /// List the Rhai API: every global function and `Machine` method the
    /// script engine registers, as generated signatures. Generated from
    /// the live engine, so it cannot drift from what scripts can call.
    Api {
        /// Emit a JSON array of signature strings instead of one per line.
        #[arg(long)]
        json: bool,
    },
}

fn main() -> ExitCode {
    // Defaults to `error`, so a script's stdout stays clean; `RUST_LOG=debug`
    // surfaces what the machine under the script is reporting.
    env_logger::init();
    let cli = Cli::parse();
    match run_command(cli.command) {
        Ok(out) => {
            print!("{out}");
            ExitCode::SUCCESS
        }
        Err(msg) => {
            eprintln!("phosphor-script: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn run_command(cmd: Command) -> Result<String, String> {
    match cmd {
        Command::Run {
            eval,
            machine,
            rompath_flag,
            rom_set,
            no_verify,
            elf,
            args,
        } => {
            let run = resolve_run(eval, rompath_flag, args)?;
            let bind = Prebind {
                machine,
                rompath: run.rompath,
                rom_set,
                no_verify,
                elf,
            };
            match run.source {
                Source::File(path) => run_script_file(&path, &bind),
                Source::Inline(text) => run_script("<inline>", &text, &bind),
                Source::Stdin => {
                    let (label, source) = read_stdin()?;
                    run_script(&label, &source, &bind)
                }
            }
        }
        Command::Machines { name } => match name.as_deref() {
            Some(n) => list_revisions(n),
            None => Ok(list_machines()),
        },
        Command::Api { json } => {
            if json {
                api_json()
            } else {
                Ok(api_text())
            }
        }
    }
}

/// Every registered machine, one per line. [`registry::all`](phosphor_machines::registry::all)
/// sorts by name, so the listing is stable.
fn list_machines() -> String {
    let mut out = String::new();
    for entry in phosphor_machines::registry::all() {
        out.push_str(entry.name);
        out.push('\n');
    }
    out
}

/// One machine's declared ROM revisions: default first and marked, with alias
/// names. Every set name printed here is a valid `--rom-set` value. Same
/// shape as the frontend's `phosphor <machine> --list`.
fn list_revisions(name: &str) -> Result<String, String> {
    let entry = phosphor_machines::registry::find(name).ok_or_else(|| {
        let avail: Vec<&str> = phosphor_machines::registry::all()
            .iter()
            .map(|e| e.name)
            .collect();
        format!("unknown machine '{name}'; available: {}", avail.join(", "))
    })?;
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
        if !notes.is_empty() {
            out.push_str(&format!(" ({})", notes.join("; ")));
        }
        out.push('\n');
    }
    Ok(out)
}

/// Every function the script engine registers, one signature per line,
/// sorted. Generated from the live engine, so the listing is what scripts
/// can actually call — including overloads, one line each.
fn api_text() -> String {
    let mut out = String::new();
    for s in api_signatures() {
        out.push_str(&s);
        out.push('\n');
    }
    out
}

/// [`api_text`] as a JSON array of signature strings.
fn api_json() -> Result<String, String> {
    serde_json::to_string_pretty(&api_signatures()).map_err(|e| format!("encoding API list: {e}"))
}

/// Generated, cleaned signatures for every registered function, sorted.
fn api_signatures() -> Vec<String> {
    let mut sigs: Vec<String> = build_engine()
        .gen_fn_signatures(false)
        .into_iter()
        .map(|s| clean_signature(&s))
        .collect();
    sigs.sort();
    sigs
}

/// Render one generated signature the way the README documents bindings:
/// the `Machine` handle by its registered name rather than its Rust handle
/// type, Rhai containers by their script names, and the fallible bindings
/// with a `throws` marker (a script `Err` surfaces as a thrown runtime
/// error). The shapes here are exactly the ones `register_machine`
/// produces, so an unknown shape passes through untouched rather than
/// being half-rewritten.
fn clean_signature(s: &str) -> String {
    let s = s.replace(
        "alloc::rc::Rc<core::cell::RefCell<phosphor_script::session::DebugSession>>",
        "Machine",
    );
    let s = s.replace("alloc::vec::Vec<rhai::types::dynamic::Dynamic>", "Array");
    let s = s.replace("alloc::vec::Vec<u8>", "Blob");
    const RESULT: &str = " -> core::result::Result<";
    const ERR: &str = ",alloc::boxed::Box<rhai::types::error::EvalAltResult>>";
    let Some(head) = s.strip_suffix(ERR) else {
        return s;
    };
    let Some((head, inner)) = head.split_once(RESULT) else {
        return s;
    };
    format!("{head} -> {inner} throws")
}

/// Where a `run`'s Rhai source comes from.
#[derive(Debug, PartialEq, Eq)]
enum Source {
    /// Read from a `.rhai` file.
    File(PathBuf),
    /// Supplied inline on the command line via `-e`.
    Inline(String),
    /// Read from stdin (the `-` positional).
    Stdin,
}

/// A `run` invocation with its positionals resolved.
#[derive(Debug, PartialEq, Eq)]
struct RunArgs {
    source: Source,
    rompath: Option<String>,
}

/// Resolve `run`'s positionals, whose meaning depends on whether the source was
/// given inline.
///
/// The subcommand grew a second way to supply source without being able to grow
/// a second positional slot: `run <script> [rompath]` was already the documented
/// form, so an optional leading `<script>` would bind a lone ROM path to the
/// script. Instead the positionals are collected and interpreted here — with
/// `-e` the sole positional is the rompath, without it the first is the source
/// and the second the rompath. `--rompath` names it explicitly either way.
fn resolve_run(
    eval: Option<String>,
    rompath_flag: Option<String>,
    args: Vec<String>,
) -> Result<RunArgs, String> {
    let mut args = args.into_iter();
    let (source, positional_rompath) = match eval {
        Some(src) => {
            // The one positional left is the rompath. Catch the two ways a
            // second source can be smuggled in there, rather than silently
            // booting a "machine" from a script path.
            match args.next() {
                Some(a) if a == "-" => {
                    return Err("both -e <SOURCE> and `-` (stdin) given; pass exactly one \
                                source"
                        .to_string());
                }
                Some(a) if a.ends_with(".rhai") => {
                    return Err(format!(
                        "both -e <SOURCE> and a script file ({a}) given; pass exactly one source"
                    ));
                }
                rompath => (Source::Inline(src), rompath),
            }
        }
        None => {
            let script = args.next().ok_or_else(|| {
                "no script: pass a <script.rhai> path, `-` to read stdin, or -e <SOURCE>"
                    .to_string()
            })?;
            let source = if script == "-" {
                Source::Stdin
            } else {
                Source::File(PathBuf::from(script))
            };
            (source, args.next())
        }
    };

    if let Some(extra) = args.next() {
        return Err(format!("unexpected extra argument: {extra}"));
    }

    let rompath = match (positional_rompath, rompath_flag) {
        (Some(pos), Some(flag)) => {
            return Err(format!(
                "rompath given twice: {pos} (positional) and {flag} (--rompath)"
            ));
        }
        (rompath, None) | (None, rompath) => rompath,
    };

    Ok(RunArgs { source, rompath })
}

/// Load stdin, returning the label errors should name it by and the Rhai text
/// itself.
fn read_stdin() -> Result<(String, String), String> {
    let mut text = String::new();
    std::io::stdin()
        .read_to_string(&mut text)
        .map_err(|e| format!("reading script from stdin: {e}"))?;
    Ok(("<stdin>".to_string(), text))
}

/// What `run` was told about the scope it evaluates in: the pre-bound
/// machine `m` and how to open it.
#[derive(Default)]
struct Prebind {
    machine: Option<String>,
    rompath: Option<String>,
    rom_set: Option<String>,
    no_verify: bool,
    elf: Vec<PathBuf>,
}

/// Push the pre-bound machine handle `m` when both `machine` and `rompath` are
/// supplied, with its ELF files loaded.
fn bind_machine(scope: &mut Scope, bind: &Prebind) -> Result<(), String> {
    match (bind.machine.as_deref(), bind.rompath.as_deref()) {
        (Some(name), Some(path)) => {
            let m = match (bind.rom_set.as_deref(), bind.no_verify) {
                (Some(set), true) => open_machine_set_lenient(name, path, set)?,
                (Some(set), false) => open_machine_set(name, path, set)?,
                (None, true) => open_machine_lenient(name, path)?,
                (None, false) => open_machine(name, path)?,
            };
            if !bind.elf.is_empty() {
                m.borrow_mut().load_elf(&bind.elf)?;
            }
            scope.push("m", m);
            Ok(())
        }
        (None, None) if !bind.elf.is_empty() => Err(
            "--elf loads symbols for the pre-bound `m`, which needs --machine <name> and \
             <rompath>; a script that opens its own machine calls m.load_elf(path)"
                .to_string(),
        ),
        (None, None) => Ok(()),
        _ => Err(
            "both --machine <name> and <rompath> are required to pre-bind `m` \
             (or pass neither and let the script call open())"
                .to_string(),
        ),
    }
}

/// Evaluate `source` in the scope `bind` describes. `label` names the source
/// in error messages (`<inline>` or `<stdin>`). Returns whatever should be
/// written to stdout (empty here: the script drives its own `print` output).
fn run_script(label: &str, source: &str, bind: &Prebind) -> Result<String, String> {
    let engine = build_engine();
    let mut scope = Scope::new();
    bind_machine(&mut scope, bind)?;

    engine
        .run_with_scope(&mut scope, source)
        .map_err(|e| format!("{label}: {e}"))?;
    Ok(String::new())
}

/// Evaluate the script file at `path`, pre-binding `m` the same way
/// [`run_script`] does.
///
/// The file is compiled with its path set as the AST source, so `import`
/// statements resolve relative to the script's directory rather than the
/// process working directory. That is what lets a script pull in library code
/// from sibling `.rhai` files. Inline and stdin sources have no file to be
/// relative to, so their imports keep resolving from the working directory.
fn run_script_file(path: &Path, bind: &Prebind) -> Result<String, String> {
    let engine = build_engine();
    let mut scope = Scope::new();
    bind_machine(&mut scope, bind)?;

    let label = path.display().to_string();
    let ast = engine
        .compile_file_with_scope(&scope, path.to_path_buf())
        .map_err(|e| format!("{label}: {e}"))?;
    engine
        .run_ast_with_scope(&mut scope, &ast)
        .map_err(|e| format!("{label}: {e}"))?;
    Ok(String::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn file_form_keeps_script_then_rompath() {
        let run = resolve_run(None, None, args(&["capture.rhai", "/roms"])).unwrap();
        assert_eq!(run.source, Source::File(PathBuf::from("capture.rhai")));
        assert_eq!(run.rompath.as_deref(), Some("/roms"));
    }

    #[test]
    fn file_form_without_rompath() {
        let run = resolve_run(None, None, args(&["capture.rhai"])).unwrap();
        assert_eq!(run.source, Source::File(PathBuf::from("capture.rhai")));
        assert_eq!(run.rompath, None);
    }

    #[test]
    fn inline_form_binds_lone_positional_to_rompath() {
        let run = resolve_run(Some("m.reset();".into()), None, args(&["/roms"])).unwrap();
        assert_eq!(run.source, Source::Inline("m.reset();".into()));
        assert_eq!(run.rompath.as_deref(), Some("/roms"));
    }

    #[test]
    fn inline_form_without_rompath() {
        let run = resolve_run(Some("print(1);".into()), None, args(&[])).unwrap();
        assert_eq!(run.source, Source::Inline("print(1);".into()));
        assert_eq!(run.rompath, None);
    }

    #[test]
    fn dash_reads_stdin() {
        let run = resolve_run(None, None, args(&["-", "/roms"])).unwrap();
        assert_eq!(run.source, Source::Stdin);
        assert_eq!(run.rompath.as_deref(), Some("/roms"));
    }

    #[test]
    fn rompath_flag_works_in_both_forms() {
        let run = resolve_run(Some("print(1);".into()), Some("/roms".into()), args(&[])).unwrap();
        assert_eq!(run.rompath.as_deref(), Some("/roms"));

        let run = resolve_run(None, Some("/roms".into()), args(&["capture.rhai"])).unwrap();
        assert_eq!(run.source, Source::File(PathBuf::from("capture.rhai")));
        assert_eq!(run.rompath.as_deref(), Some("/roms"));
    }

    #[test]
    fn missing_source_errors() {
        let err = resolve_run(None, None, args(&[])).unwrap_err();
        assert!(err.contains("no script"), "{err}");
    }

    #[test]
    fn inline_plus_script_file_errors() {
        let err = resolve_run(Some("print(1);".into()), None, args(&["capture.rhai"])).unwrap_err();
        assert!(err.contains("exactly one source"), "{err}");
    }

    #[test]
    fn inline_plus_stdin_errors() {
        let err = resolve_run(Some("print(1);".into()), None, args(&["-"])).unwrap_err();
        assert!(err.contains("exactly one source"), "{err}");
    }

    #[test]
    fn rompath_given_twice_errors() {
        let err = resolve_run(None, Some("/b".into()), args(&["capture.rhai", "/a"])).unwrap_err();
        assert!(err.contains("rompath given twice"), "{err}");
    }

    #[test]
    fn extra_positional_errors() {
        let err = resolve_run(None, None, args(&["capture.rhai", "/roms", "junk"])).unwrap_err();
        assert!(err.contains("unexpected extra argument"), "{err}");
    }

    #[test]
    fn clean_signature_renders_bindings_the_readme_way() {
        assert_eq!(
            clean_signature(
                "open(_: string, _: string) -> core::result::Result<alloc::rc::Rc<core::cell::RefCell<phosphor_script::session::DebugSession>>,alloc::boxed::Box<rhai::types::error::EvalAltResult>>"
            ),
            "open(_: string, _: string) -> Machine throws"
        );
        assert_eq!(
            clean_signature(
                "exceptions(_: &mut Machine, _: i64, _: bool, _: i64) -> core::result::Result<alloc::vec::Vec<rhai::types::dynamic::Dynamic>,alloc::boxed::Box<rhai::types::error::EvalAltResult>>"
            ),
            "exceptions(_: &mut Machine, _: i64, _: bool, _: i64) -> Array throws"
        );
        assert_eq!(
            clean_signature(
                "save_state(_: &mut Machine) -> core::result::Result<alloc::vec::Vec<u8>,alloc::boxed::Box<rhai::types::error::EvalAltResult>>"
            ),
            "save_state(_: &mut Machine) -> Blob throws"
        );
        // Plain returns have nothing to clean.
        assert_eq!(
            clean_signature("regs(_: &mut Machine, _: i64) -> map"),
            "regs(_: &mut Machine, _: i64) -> map"
        );
        // Unknown shapes pass through untouched.
        assert_eq!(clean_signature("frob(_) -> ???"), "frob(_) -> ???");
    }

    #[test]
    fn machines_lists_the_registry() {
        let out = list_machines();
        assert!(out.lines().any(|l| l == "galaga"), "{out}");
        assert!(out.lines().any(|l| l == "marblemadness"), "{out}");
    }

    #[test]
    fn revisions_name_the_default_first() {
        let out = list_revisions("galaga").unwrap();
        let mut lines = out.lines();
        assert_eq!(lines.next().unwrap(), "galaga ROM sets (default first):");
        assert!(lines.next().unwrap().contains("(default)"), "{out}");
        let Err(err) = list_revisions("not-a-machine") else {
            panic!("unknown machine must fail");
        };
        assert!(err.contains("not-a-machine"), "{err}");
    }

    #[test]
    fn api_lists_every_binding() {
        let sigs = api_signatures();
        for want in [
            "open(_: string, _: string) -> Machine throws",
            "open(_: string, _: string, _: string) -> Machine throws",
            "open_lenient(_: string, _: string) -> Machine throws",
            "open_lenient(_: string, _: string, _: string) -> Machine throws",
            "exceptions(_: &mut Machine, _: i64, _: bool, _: i64) -> Array throws",
            "read(_: &mut Machine, _: i64, _: string) -> i64 throws",
            "load_elf(_: &mut Machine, _: string) -> () throws",
        ] {
            assert!(sigs.iter().any(|s| s == want), "{sigs:?}");
        }
        // The JSON form is the same list as an array.
        let json = api_json().unwrap();
        assert!(
            json.starts_with('[') && json.contains("exceptions("),
            "{json}"
        );
    }

    #[test]
    fn file_imports_resolve_relative_to_script() {
        use std::sync::atomic::{AtomicU64, Ordering};

        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "phosphor-script-import-{}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let lib = dir.join("lib.rhai");
        let main = dir.join("main.rhai");
        std::fs::write(&lib, "fn answer() { 42 }\n").unwrap();
        std::fs::write(
            &main,
            "import \"lib\" as lib;\nif lib::answer() != 42 { throw \"bad import\"; }\n",
        )
        .unwrap();

        let result = run_script_file(&main, &Prebind::default());
        std::fs::remove_dir_all(&dir).ok();
        assert!(result.is_ok(), "{result:?}");
    }

    /// `--elf` with nothing to load it into is an error, not ignored: a
    /// script that opens its own machine would otherwise find every name
    /// unresolved and blame the ELF.
    #[test]
    fn elf_without_a_prebound_machine_errors() {
        let bind = Prebind {
            elf: vec![PathBuf::from("game.elf")],
            ..Prebind::default()
        };
        let err = run_script("<inline>", "1", &bind).unwrap_err();
        assert!(err.contains("m.load_elf"), "{err}");
    }
}
