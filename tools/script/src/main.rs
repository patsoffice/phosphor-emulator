//! `phosphor-script` CLI — a headless Rhai script runner for phosphor machines.
//!
//! Reads Rhai source — from a `.rhai` file, inline via `-e`, or stdin via `-` —
//! builds the engine (see [`phosphor_script::rhai_api`]), optionally pre-binds a
//! machine handle `m` when `--machine` + a rompath are given, evaluates the
//! source, and returns an [`ExitCode`]. Output convention mirrors `disasm`: the
//! script's own `print`/`debug` go to stdout; errors go to stderr and exit
//! non-zero.
//!
//! `--json` splits that stream the way the rest of the repo's CLIs do, because
//! the result becomes the parseable product: the script's final expression goes
//! to stdout as JSON and `print`/`debug` move to stderr.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use rhai::{Dynamic, Map, Scope};

use phosphor_script::{
    Machine, build_engine, open_machine, open_machine_lenient, open_machine_set,
    open_machine_set_lenient,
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
        /// Set `params.KEY` to the string VALUE in the script. Repeatable;
        /// an undefined key reads as `()`. For one script that covers
        /// several targets, since `import` takes only a literal path.
        #[arg(long, value_name = "KEY=VALUE")]
        define: Vec<String>,
        /// Directory to search for `import`ed modules, after the importing
        /// script's own directory. Repeatable, earlier paths win.
        ///
        /// Without this an `import "mach"` only resolves beside the script, so
        /// a one-off probe has to be written into the tree next to the library
        /// it wants. `PHOSPHOR_SCRIPT_PATH` sets the same thing as a
        /// `:`-separated list, so a shared library need not be named on every
        /// invocation.
        #[arg(long = "script-path", short = 'I', value_name = "DIR")]
        script_paths: Vec<PathBuf>,
        /// Write the script's final expression to stdout as JSON, and send
        /// `print`/`debug` to stderr so stdout carries only the result.
        ///
        /// Without this a script's only channel is `print`, so a caller reads
        /// a verdict by grepping prose. With it the verdict is a value:
        /// end the script with a map and parse it.
        #[arg(long)]
        json: bool,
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
            define,
            script_paths,
            json,
            args,
        } => {
            let run = resolve_run(eval, rompath_flag, args)?;
            let bind = Prebind {
                machine,
                rompath: run.rompath,
                rom_set,
                no_verify,
                elf,
                params: parse_defines(&define)?,
                script_paths: search_paths(script_paths),
                json,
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
/// machine `m` and how to open it, and the `params` map.
#[derive(Default)]
struct Prebind {
    machine: Option<String>,
    rompath: Option<String>,
    rom_set: Option<String>,
    no_verify: bool,
    elf: Vec<PathBuf>,
    params: Map,
    /// Extra directories `import` searches, after the importing script's own.
    script_paths: Vec<PathBuf>,
    /// Emit the script's final expression as JSON, with `print` on stderr.
    json: bool,
}

/// Send `print`/`debug` to stderr when the result owns stdout.
///
/// The crate's own rule for its CLIs: what a script might parse goes to
/// stdout, everything about the run goes to stderr. With `--json` the result
/// is the parseable thing, so prose has to move out of its way or the stream
/// is not JSON.
fn redirect_print_for_json(engine: &mut rhai::Engine, json: bool) {
    if !json {
        return;
    }
    engine.on_print(|text| eprintln!("{text}"));
    engine.on_debug(|text, source, pos| match source {
        Some(src) => eprintln!("{text}  [{src} @ {pos:?}]"),
        None => eprintln!("{text}  [{pos:?}]"),
    });
}

/// What the run writes to stdout: the script's value as JSON, or nothing.
///
/// Without `--json` the script's own `print` output is the whole product, and
/// a trailing value is not written: scripts have always ended on whatever
/// expression happened to be last, so printing it now would add noise to every
/// existing script.
fn result_output(value: &Dynamic, json: bool) -> Result<String, String> {
    if !json {
        return Ok(String::new());
    }
    let out = to_json(value)?;
    serde_json::to_string_pretty(&out)
        .map(|s| format!("{s}\n"))
        .map_err(|e| format!("encoding the script's result: {e}"))
}

/// The script's value as JSON, for `--json`.
///
/// Hand-written rather than taken from rhai's `serde` feature, which would
/// change the engine's compiled surface for one conversion. It covers what a
/// script actually produces as a verdict: the scalars, arrays and maps the
/// bindings already return (`hits()`, `regs()`, `exceptions()` are all maps or
/// arrays of maps).
///
/// A custom type is an error rather than a stringified placeholder. A script
/// ending in `m` or a `Snapshot` has not produced a result, and quietly
/// emitting `"Machine"` would be a verdict that looks like data.
fn to_json(value: &Dynamic) -> Result<serde_json::Value, String> {
    use serde_json::Value;

    if value.is_unit() {
        return Ok(Value::Null);
    }
    if let Ok(b) = value.as_bool() {
        return Ok(Value::Bool(b));
    }
    if let Ok(i) = value.as_int() {
        return Ok(Value::Number(i.into()));
    }
    if let Ok(f) = value.as_float() {
        return serde_json::Number::from_f64(f)
            .map(Value::Number)
            .ok_or_else(|| format!("the script's result {f} is not representable in JSON"));
    }
    if value.is_string() {
        return Ok(Value::String(value.clone().into_string()?));
    }
    if value.is_array() {
        let items = value
            .clone()
            .into_array()
            .map_err(|e| format!("reading the script's array result: {e}"))?;
        return items
            .iter()
            .map(to_json)
            .collect::<Result<_, _>>()
            .map(Value::Array);
    }
    if value.is_map() {
        let map = value
            .clone()
            .try_cast::<Map>()
            .ok_or_else(|| "reading the script's map result".to_string())?;
        let mut out = serde_json::Map::new();
        for (k, v) in &map {
            out.insert(k.to_string(), to_json(v)?);
        }
        return Ok(Value::Object(out));
    }
    if value.is_blob() {
        let bytes = value
            .clone()
            .into_blob()
            .map_err(|e| format!("reading the script's blob result: {e}"))?;
        return Ok(Value::Array(
            bytes.iter().map(|b| Value::Number((*b).into())).collect(),
        ));
    }
    Err(format!(
        "the script's result is a {}, which has no JSON form; end the script with a value \
         (a map, an array, a number or a string)",
        value.type_name()
    ))
}

/// The `import` search path: `--script-path` first, then
/// `PHOSPHOR_SCRIPT_PATH` split on `:`.
///
/// The environment variable exists so a shared script library does not have to
/// be named on every invocation, which is the difference between a probe being
/// a one-liner and being a chore. Empty entries are dropped rather than
/// resolving to the working directory, since `A::B` and a trailing `:` are
/// easy to write by accident and a silent extra search path is hard to notice.
fn search_paths(mut from_flags: Vec<PathBuf>) -> Vec<PathBuf> {
    if let Ok(env) = std::env::var("PHOSPHOR_SCRIPT_PATH") {
        from_flags.extend(
            env.split(':')
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from),
        );
    }
    from_flags
}

/// The `params` map from `--define KEY=VALUE` arguments. Values stay
/// strings: the script converts what it needs (`parse_int`, or a string
/// address, which the address bindings take as is). A key given twice is
/// an error rather than a silent winner, as with the rompath.
fn parse_defines(defines: &[String]) -> Result<Map, String> {
    let mut params = Map::new();
    for d in defines {
        let (key, value) = d
            .split_once('=')
            .ok_or_else(|| format!("--define {d:?} needs the form KEY=VALUE"))?;
        if key.is_empty() {
            return Err(format!("--define {d:?} has an empty key"));
        }
        if params
            .insert(key.into(), Dynamic::from(value.to_string()))
            .is_some()
        {
            return Err(format!("--define {key} given twice"));
        }
    }
    Ok(params)
}

/// The scope a `run` evaluates in: `params` always (empty without
/// `--define`, so `params.x` reads `()` rather than failing on an unknown
/// variable), and `m` when a machine is pre-bound.
/// Returns the scope and the bound handle, if one was bound: the caller also
/// registers it as `machine()` so script functions can reach it. See
/// [`phosphor_script::register_machine_handle`].
fn scope_for(bind: &Prebind) -> Result<(Scope<'static>, Option<Machine>), String> {
    let mut scope = Scope::new();
    scope.push_constant("params", bind.params.clone());
    let m = bind_machine(&mut scope, bind)?;
    Ok((scope, m))
}

/// Push the pre-bound machine handle `m` when both `machine` and `rompath` are
/// supplied, with its ELF files loaded.
fn bind_machine(scope: &mut Scope, bind: &Prebind) -> Result<Option<Machine>, String> {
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
            scope.push("m", m.clone());
            Ok(Some(m))
        }
        (None, None) if !bind.elf.is_empty() => Err(
            "--elf loads symbols for the pre-bound `m`, which needs --machine <name> and \
             <rompath>; a script that opens its own machine calls m.load_elf(path)"
                .to_string(),
        ),
        (None, None) => Ok(None),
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
    let mut engine = build_engine();
    phosphor_script::set_script_search_paths(&mut engine, &bind.script_paths);
    redirect_print_for_json(&mut engine, bind.json);
    let (mut scope, m) = scope_for(bind)?;
    if let Some(m) = m {
        phosphor_script::register_machine_handle(&mut engine, m);
    }
    let value = engine
        .eval_with_scope::<Dynamic>(&mut scope, source)
        .map_err(|e| format!("{label}: {e}"))?;
    result_output(&value, bind.json).map_err(|e| format!("{label}: {e}"))
}

/// Evaluate the script file at `path` in the same scope [`run_script`]
/// builds.
///
/// The file is compiled with its path set as the AST source, so `import`
/// statements resolve relative to the script's directory rather than the
/// process working directory. That is what lets a script pull in library code
/// from sibling `.rhai` files. Inline and stdin sources have no file to be
/// relative to, so their imports keep resolving from the working directory.
fn run_script_file(path: &Path, bind: &Prebind) -> Result<String, String> {
    let mut engine = build_engine();
    phosphor_script::set_script_search_paths(&mut engine, &bind.script_paths);
    let (mut scope, m) = scope_for(bind)?;
    if let Some(m) = m {
        phosphor_script::register_machine_handle(&mut engine, m);
    }

    let label = path.display().to_string();
    let ast = engine
        .compile_file_with_scope(&scope, path.to_path_buf())
        .map_err(|e| format!("{label}: {e}"))?;
    let value = engine
        .eval_ast_with_scope::<Dynamic>(&mut scope, &ast)
        .map_err(|e| format!("{label}: {e}"))?;
    result_output(&value, bind.json).map_err(|e| format!("{label}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    /// The shapes a verdict actually takes: a map of scalars, nested arrays,
    /// and the unit a script that printed its way to an answer returns.
    #[test]
    fn a_script_result_becomes_the_json_a_caller_can_parse() {
        let engine = build_engine();

        let value: Dynamic = engine
            .eval(r#"#{ verdict: "ok", hits: 3, clean: true, where: [1, 2] }"#)
            .expect("evaluates");
        let json = to_json(&value).expect("converts");
        assert_eq!(json["verdict"], serde_json::json!("ok"));
        assert_eq!(json["hits"], serde_json::json!(3));
        assert_eq!(json["clean"], serde_json::json!(true));
        assert_eq!(json["where"], serde_json::json!([1, 2]));

        let unit: Dynamic = engine.eval("()").expect("evaluates");
        assert_eq!(to_json(&unit).expect("converts"), serde_json::Value::Null);

        let nested: Dynamic = engine.eval("[[1], [2, 3]]").expect("evaluates");
        assert_eq!(
            to_json(&nested).expect("converts"),
            serde_json::json!([[1], [2, 3]])
        );
    }

    /// A custom type is refused rather than stringified. A script ending on
    /// `m` has not produced a result, and `"Machine"` in the output would be a
    /// verdict that looks like data.
    #[test]
    fn a_custom_type_result_is_an_error_naming_the_type() {
        // Any type the conversion does not know; a `Machine` or a `Snapshot`
        // reaches the same branch and needs a booted machine to build.
        let value = Dynamic::from(std::time::Duration::from_secs(1));
        let err = to_json(&value).expect_err("no JSON form");
        assert!(err.contains("no JSON form"), "{err}");
        assert!(err.contains("end the script with a value"), "{err}");
    }

    /// Without `--json` nothing is written to stdout by the runner, so every
    /// existing script keeps its `print` output as its whole product.
    #[test]
    fn the_default_run_writes_no_result() {
        let engine = build_engine();
        let value: Dynamic = engine.eval("42").expect("evaluates");
        assert_eq!(result_output(&value, false).expect("ok"), "");
        assert_eq!(result_output(&value, true).expect("ok"), "42\n");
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

    #[test]
    fn defines_become_string_params() {
        let params = parse_defines(&args(&["target=ours", "entry=0x26BEE", "expr=a=b"])).unwrap();
        let get = |k: &str| params[k].clone().into_string().unwrap();
        assert_eq!(get("target"), "ours");
        assert_eq!(get("entry"), "0x26BEE", "values stay strings");
        assert_eq!(get("expr"), "a=b", "only the first = splits");
    }

    #[test]
    fn malformed_and_repeated_defines_error() {
        let err = parse_defines(&args(&["target"])).unwrap_err();
        assert!(err.contains("KEY=VALUE"), "{err}");
        let err = parse_defines(&args(&["=ours"])).unwrap_err();
        assert!(err.contains("empty key"), "{err}");
        let err = parse_defines(&args(&["t=a", "t=b"])).unwrap_err();
        assert!(err.contains("given twice"), "{err}");
    }

    /// `params` is in scope for every source form, with or without
    /// `--define`, and an undefined key reads as `()` so a script can
    /// default it.
    #[test]
    fn scripts_see_params() {
        let bind = Prebind {
            params: parse_defines(&args(&["target=ours"])).unwrap(),
            ..Prebind::default()
        };
        let script = r#"
            if params.target != "ours" { throw "target"; }
            if params.missing != () { throw "missing"; }
            let t = params.other ?? "rom";
            if t != "rom" { throw "default"; }
        "#;
        assert_eq!(run_script("<inline>", script, &bind), Ok(String::new()));

        let dir =
            std::env::temp_dir().join(format!("phosphor-script-params-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("params.rhai");
        std::fs::write(&file, script).unwrap();
        let result = run_script_file(&file, &bind);
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(result, Ok(String::new()));

        let none = run_script("<inline>", "params.len()", &Prebind::default());
        assert_eq!(none, Ok(String::new()), "an empty map without --define");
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
