# Design: Attaching phosphor-mcp to a Running Frontend

> **Status: implemented 2026-12-06** (accepted the same day). Beads child
> `phosphor-emulator-mcp-server-uim2.9`. The decisions at the end were taken
> as proposed: the frontend becomes the first control-protocol consumer that
> [`session-commands.md`](session-commands.md) foresaw, the engine moves to
> its own synchronous crate, the user's inputs are logged, and every frame of
> an agent's run is presented. [Implementation notes](#implementation-notes)
> records what reading the frontend added.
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

## Decisions

1. **Lift the non-goal:** yes. The frontend is a control-protocol consumer,
   with `serde_json` for the socket's framing.
2. **Crate split:** `phosphor-debugger`, a synchronous crate both hosts use.
3. **User input while attached:** logged into the engine's history.
4. **Rendering during an agent's run:** every frame is presented.

## Implementation notes

Reading the frontend before writing it settled four things the proposal
left open.

- **Frames go through the engine whenever the socket is on.** The frontend
  runs frames with `machine.run_frame()` inside `execute_frame`, which the
  session's frame accounting never sees, and the engine's whole timeline is
  that accounting. Running each frame the frontend plays through the engine
  keeps the timeline counting, delivers events the agent logged for later
  frames (the release of a timed press), and keeps watch hits and watchdog
  fires for the agent's next report. The socket is enabled at launch, so
  the history covers the session from power-on, and an agent that connects
  late can still go back to frame 0.
- **The frontend's sub-frame steps are refused while the socket is on.** An
  instruction or cycle step moves the machine part way into a frame behind
  the engine's back, and the next replay would land somewhere else. Pause
  and frame advance still work; the agent's `run_until` and `trace` cover
  stepping. The drain refuses the step with that reason, as it refuses
  steps during a movie take.
- **Everything the user does that changes the machine is logged, not only
  input.** The reset button, a DIP change and a memory edit from the debug
  panel become history events beside inputs, so `run_to_frame` reproduces
  them. A hard reset or a movie arm rebuilds from ROM, which starts a new
  timeline: the history is cleared, as `reload` clears it. A save-state load
  cannot be replayed at all, so after one `run_to_frame` refuses with the
  frame it happened at, until the next rebuild.
- **The cold boot is the frontend's.** Its rebuild carries NVRAM and DIP
  settings across from the running machine; a `Harness::build` would not, and
  replay would start from a different machine. The engine takes the
  frontend's rebuild as a host-supplied boot.

## What the live run found

Driving the real window through `phosphor-mcp --attach` on Marble Madness
turned up two things the in-process tests could not.

- **Shutdown unwraps the shared session** to hand the machine back to `main`
  for its NVRAM write, and the engine still held a reference, so quitting
  with the socket on panicked. The engine is dropped first now.
- **A resting gamepad stick streams noise** (about 1000 of 32768 here), and
  counting it as input dropped during a call forced a resync after every
  call, which logged every binding into the history. Only key, button and
  past-the-deadzone stick events count now, and the history holds steady
  across calls.

A device control from the debug panel also ends exact replay, like a state
load, since a cold boot cannot reproduce it.
