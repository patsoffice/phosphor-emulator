# Design: Attaching phosphor-mcp to a Running Frontend

> **Status: proposed, not accepted.** Beads child
> `phosphor-emulator-mcp-server-uim2.9` (P4, optional). It needs a decision
> before any code: [`session-commands.md`](session-commands.md) lists an MCP
> server among the frontend's non-goals, and this design would make the
> frontend the first consumer of a control protocol, which that document
> says must justify its own serialization. The open decisions are at the end.
>
> Related: [`mcp-server.md`](mcp-server.md) (the server and its engine),
> [`input-movie.md`](input-movie.md) (the movie lock).

## Goal

Let the user watch, in the SDL window, while an agent drives the machine
through the same tools it uses headless: `run_frames`, `run_until`,
`trace`, `where`, `video`, `watch`, and the rest. Today the two never meet:
`phosphor-mcp` boots its own machine on its own thread, and the frontend
runs another.

## What the frontend already has

- **A shared `DebugSession`.** `emulator.rs` wraps its machine in
  `Rc<RefCell<DebugSession>>` for the Rhai console, and rebuilds replace the
  session in place.
- **A safe point to touch it.** After each frame the loop drops the machine
  borrow and evaluates any pending console command against the session. That
  is the same moment the session-command drain was built around: nothing
  holds the machine, and the next frame has not started.
- **A lock.** `DebugSession::set_locked` follows the movie mode every frame,
  so mutating verbs are refused while a take records or replays and reads
  stay available.

## Proposal

**1. The engine moves out of the transport.** `phosphor-mcp` keeps rmcp and
tokio, which its manifest promises never reach the frontend. Its `engine`,
`symbols` and `lines` modules (all synchronous, built on `DebugSession`) move
to a new library crate, `phosphor-debugger`, with no async dependencies.
`phosphor-mcp` and the frontend both depend on it. This is the only change
to the crate graph, and it adds no cycle.

**2. The frontend listens on a local socket, opt-in.** `--debug-socket PATH`
(off by default) starts a listener thread that accepts one connection on a
Unix-domain socket (a named pipe on Windows) and reads newline-delimited JSON
requests, each a tool name and its arguments, exactly as MCP's `tools/call`
carries them. The thread only moves bytes: it posts each request into a
channel and blocks on the reply. No TCP, so nothing is reachable off the
machine, and a socket file's permissions decide who may connect.

**3. Requests run at the console's point, one per frame boundary.** The loop
takes at most one request after the frame, where it evaluates the console,
and runs it against an `Engine` that wraps the shared session. A long
`run_frames` runs whole frames inside that one request, presenting each
frame to the window as it goes so the user sees the run, and checks the
cancel flag between frames as headless does. While a request runs, the
frontend's own pause and step controls are disabled, and the window title
says the agent is driving.

**4. `phosphor-mcp --attach PATH` becomes a proxy.** Started by the agent's
client as usual, it serves MCP on stdio and forwards each tool call over the
socket instead of to a local engine. The tool list and the replies are the
engine's, so an agent cannot tell attached from headless except by `status`,
which says so.

**5. The engine borrows, and rebuilds through the loop.** The engine owns
its session headless; attached, it holds the shared one. `run_to_frame`,
`reload` and `load_image` build a fresh machine, which attached must go
through the loop's rebuild path (the drain's `Effects::rebuild`), so the
window, audio and input bindings follow the new machine.

## The hard part: two drivers, one timeline

The engine's replay log is what makes `run_to_frame` exact. Inputs the user
gives the window are not in it, so a replay after the user plays drops them
and lands somewhere else, which reads as nondeterminism. Three answers, and
this proposal takes the first:

- **The user's inputs are logged into the engine's log** at the frame and
  cycle they reach the machine, as the agent's are. Replay stays exact, and
  `history` shows both, tagged by who sent them.
- Lock the user's inputs while attached. Simple, but it removes the case
  where the user demonstrates something for the agent to inspect.
- Accept the divergence and say so in `status`. Cheap, and it would make
  the one exact way back silently inexact.

A movie take keeps its lock: while the frontend records or replays, the
engine's mutating tools are refused with the reason, as the console's are.

## Not proposed

- No second machine in the frontend and no state copying between processes:
  the frontend's machine is the one the agent drives.
- No remote access. A TCP listener can come later as its own decision.
- No change to the headless server's behavior or tool surface.

## Decisions needed

1. **Lift the non-goal?** Make the frontend a control-protocol consumer, with
   `serde_json` for the socket's framing, as `session-commands.md` foresaw.
2. **Crate split:** `phosphor-debugger` as above, or a cargo feature on
   `phosphor-mcp` that leaves rmcp and tokio out for the frontend.
3. **User input while attached:** log it (proposed), lock it, or accept the
   divergence.
4. **Rendering during an agent's run:** present every frame (proposed; costs
   the window's frame time on long runs), or only the last.
