{
  description = "Phosphor Emulator — cycle-accurate retro CPU emulator framework";

  inputs = {
    # Tracks the nixos-unstable branch rather than a fixed rev. The exact commit
    # is still pinned — in flake.lock — so builds stay reproducible; the branch
    # is what lets `nix flake update` actually move the toolchain forward. A rev
    # here would have made that command a no-op for nixpkgs.
    # Bump with: nix flake update
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    flake-compat = {
      url = "github:edolstra/flake-compat";
      flake = false;
    };
  };

  outputs = { self, nixpkgs, flake-utils, ... }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = import nixpkgs { inherit system; };
        isLinux = pkgs.stdenv.hostPlatform.isLinux;
        linuxPkgs = pkgs.lib.optionals isLinux [
          pkgs.wayland
          pkgs.wayland-protocols
          pkgs.libxkbcommon
        ];
        linuxLibs = pkgs.lib.optionals isLinux [
          pkgs.wayland
          pkgs.libxkbcommon
        ];
      in
      {
        devShells.default = pkgs.mkShell {
          buildInputs = [
            pkgs.cargo
            pkgs.rustc
            pkgs.clippy
            pkgs.rustfmt
            pkgs.clang
            # The `llvm-*` binaries, which `pkgs.clang` does not carry:
            # `llvm-nm`, `llvm-objdump`, `llvm-dwarfdump`, `llvm-readelf`.
            #
            # `llvm-nm` over an rlib is what tells a link failure about a
            # damaged archive from one about a missing library. rustc's
            # anonymous constants carry a `.llvm.<hash>` uniquing suffix, so
            # grouping an rlib's symbols by that suffix and looking for a group
            # with undefined references and no definition finds an incomplete
            # archive directly, where the linker only reports the symptom as
            # "undefined reference to anon.<hash>". That is a `cargo clean -p
            # <crate>` away once named, and guesswork until then.
            #
            # `llvm-dwarfdump --debug-line` and `--debug-frame` also print a
            # line program and a CIE in the shape `phosphor-symbols` reads them,
            # which is the difference between "our line table is wrong" and
            # "the build emitted that".
            #
            # binutils' `objdump`, `nm` and `readelf` arrive with stdenv either
            # way, so this adds LLVM's reading of a file rather than the only
            # one. Pinned here because nothing may be assumed of the host: the
            # shell is the whole toolchain.
            pkgs.llvm
            pkgs.sdl3
            pkgs.pkg-config
            pkgs.libGL
            pkgs.ast-grep # structural (AST-aware) search/replace for code mods
            # Alfred Arnold's macro assembler, and the p2bin that turns its code
            # file into a raw image. Assembles the synthetic conformance ROMs in
            # machines/tests/roms, which are our own source rather than arcade
            # ROMs and so can be committed and rebuilt. Chosen over the 6809-only
            # lwtools, which nixpkgs does not carry: asl targets 6502, Z80, 68000
            # and the rest, so a conformance ROM for a second board needs no new
            # assembler here.
            pkgs.asl
            # RustSec advisory check over Cargo.lock: `cargo audit`. The tree is
            # mostly inert for an offline emulator, but `zip` and `flate2` parse
            # ROM archives from wherever the user got them, so that path is worth
            # watching. Lives here so the check runs in the same shell as the
            # build rather than needing an ad-hoc `cargo install`.
            pkgs.cargo-audit
            # Renders the netlists in docs/schematics to the SVGs committed
            # beside them, via docs/schematics/render.sh. Auto-places and
            # auto-routes through ELK, so a circuit excerpt is written as nets
            # and never as coordinates. Chosen over KiCad, whose schematic side
            # has no scripting API and whose file format would put every symbol
            # placement and wire segment in the diff by hand.
            pkgs.netlistsvg
            # Reads the scanned operator manuals the schematics in
            # docs/schematics are transcribed from: `pdfinfo` for the page
            # count, `pdftoppm` to render a sheet to an image worth looking at,
            # `pdftotext` for the parts lists. Those manuals are the source for
            # every audio-output and video-timing reading in the tree, and
            # without this the only way to open one is an ad-hoc `brew install`
            # outside the pinned shell.
            pkgs.poppler-utils
            # Reads cargo's JSON build output in scripts/test.sh, which needs
            # each test binary's path and package directory to run it the way
            # `cargo test` would.
            pkgs.jq
          ] ++ linuxPkgs;

          LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath ([
            pkgs.sdl3
            pkgs.libGL
          ] ++ linuxLibs);

          shellHook = ''
            export CC="${pkgs.clang}/bin/clang"
            export CXX="${pkgs.clang}/bin/clang++"
            # Tells the conformance-ROM drift guard that an assembler is
            # supposed to be on PATH here, so a missing one is a failure rather
            # than a skip. Without this the guard reports green whenever the
            # toolchain is absent, which is exactly how it reported green while
            # no assembler existed anywhere. CI sets nothing and still skips.
            export PHOSPHOR_ASM=1

            # Prefer SDL's native Wayland backend on a Wayland session.
            #
            # This overrides a decision SDL makes deliberately rather than
            # supplying something it was missing. SDL3 probes Wayland, and
            # where the compositor does not advertise `wp_fifo_manager_v1`
            # (niri does not) it takes X11 through XWayland instead, wanting
            # that protocol for frame pacing. Every backend's libraries are
            # reachable either way: nixpkgs patches libdecor, wayland and
            # libX11 into SDL3's own RUNPATH, so this is a preference and not
            # a fix for a missing library.
            #
            # Scoped to this dev shell on purpose. XWayland works here (the
            # evdev-mouse path in the frontend handles both backends), so the
            # frontend itself should not impose this on every Wayland
            # compositor that lacks the protocol. An explicit
            # SDL_VIDEO_DRIVER wins, and the frontend logs which backend SDL
            # settled on. Inert where WAYLAND_DISPLAY is unset, macOS
            # included.
            if [ -n "$WAYLAND_DISPLAY" ] && [ -z "$SDL_VIDEO_DRIVER" ]; then
              export SDL_VIDEO_DRIVER=wayland
            fi
          '';
        };
      });
}
