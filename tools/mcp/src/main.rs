//! `phosphor-mcp`: an MCP server over stdio for one emulated machine.
//!
//! Normally launched with no arguments: the session picks the machine, ROM
//! set and ELF files with the `open` tool, so a project's MCP config names
//! only the command. The flags below boot a machine before the first call,
//! for a quick manual session:
//!
//! ```text
//! phosphor-mcp --machine skyhook --rom /abs/build/skyhook.zip --elf /abs/build/game.elf
//! ```
//!
//! `--attach PATH` drives a running frontend's machine instead, through the
//! debug socket the frontend serves with `--debug-socket PATH`.
//!
//! stdout is the protocol. Everything else, including the boot log, goes to
//! stderr (`RUST_LOG` widens or silences it).

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use phosphor_mcp::{Boot, PhosphorServer, Worker};
use rmcp::ServiceExt;

#[derive(Parser)]
#[command(about = "MCP server for driving and debugging one emulated machine over stdio")]
struct Args {
    /// Registered machine to boot before the first call. Optional: without
    /// it, the session boots one with the open tool.
    #[arg(long)]
    machine: Option<String>,
    /// ROM set for --machine: a zip or a directory.
    #[arg(long, conflicts_with = "bare")]
    rom: Option<String>,
    /// Build --machine with no ROMs (for exploring a board, and for tests).
    #[arg(long)]
    bare: bool,
    /// Boot --rom even though its files do not match their recorded CRC32s: a
    /// modified dump or a development build. Every file must still be present
    /// at the right size. Also settable per call as open's no_verify.
    #[arg(long, requires = "rom")]
    no_verify: bool,
    /// An ELF file whose symbols belong to the loaded code. Repeatable.
    #[arg(long)]
    elf: Vec<PathBuf>,
    /// Drive the machine of a frontend launched with --debug-socket PATH,
    /// instead of one of this process's own. The frontend's --debug-elf
    /// files supply the symbols; open is refused.
    #[arg(long, value_name = "PATH", conflicts_with_all = ["machine", "rom", "bare", "elf"])]
    attach: Option<PathBuf>,
}

fn main() -> ExitCode {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .target(env_logger::Target::Stderr)
        .init();
    let args = Args::parse();

    let boot = match (args.machine, args.rom, args.bare) {
        (Some(machine), Some(rom_path), false) => Some(Boot::Rom {
            machine,
            rom_path,
            lenient: args.no_verify,
        }),
        (Some(machine), None, true) => Some(Boot::Bare { machine }),
        (None, None, false) => None,
        (Some(_), None, false) => {
            eprintln!("--machine needs --rom <path> (or --bare)");
            return ExitCode::from(2);
        }
        (None, _, _) => {
            eprintln!("--rom and --bare need --machine <name>");
            return ExitCode::from(2);
        }
        (Some(_), Some(_), true) => unreachable!("clap rejects --rom with --bare"),
    };

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("starting the async runtime: {e}");
            return ExitCode::FAILURE;
        }
    };

    let server = match args.attach {
        Some(path) => PhosphorServer::attached(path),
        None => PhosphorServer::new(Worker::spawn(boot, args.elf)),
    };
    let result = runtime.block_on(async move {
        let service = server
            .serve(rmcp::transport::stdio())
            .await
            .map_err(|e| format!("starting the MCP session: {e}"))?;
        service
            .waiting()
            .await
            .map_err(|e| format!("MCP session ended with an error: {e}"))?;
        Ok::<(), String>(())
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            log::error!("{e}");
            ExitCode::FAILURE
        }
    }
}
