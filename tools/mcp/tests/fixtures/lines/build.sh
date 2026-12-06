#!/bin/sh
# Rebuild lines.elf, the committed DWARF fixture for phosphor-mcp's
# source-line tests. Needs an m68k-none-elf gcc on PATH (any bare-metal
# m68k gcc with DWARF 5; the one in project-sisyphus's dev shell is what
# built the committed file). Run from this directory.
#
# The flags match a homebrew build plus -g: -O2 keeps the line table and
# the call frame information realistic. -ffile-prefix-map records paths
# relative to this directory, so the file carries no absolute path and
# the tests can read the sources next to it.
set -eu
cd "$(dirname "$0")"
# Not CC: a Nix dev shell sets that to the host compiler.
M68K_CC=${M68K_CC:-m68k-none-elf-gcc}
FLAGS="-m68010 -ffreestanding -O2 -g -ffile-prefix-map=$(pwd)=."
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
$M68K_CC $FLAGS -c main.c -o "$tmp/main.o"
$M68K_CC $FLAGS -c util.c -o "$tmp/util.o"
$M68K_CC $FLAGS -c crt0.S -o "$tmp/crt0.o"
$M68K_CC -m68010 -T fixture.ld -nostdlib -nostartfiles -o lines.elf \
    "$tmp/crt0.o" "$tmp/main.o" "$tmp/util.o" -lgcc
