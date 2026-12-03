#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 TuckerDS
# Construye los ejecutables publicables — dos variantes por SO — en build/dist/.
#
#   regrow-macos               macOS x86_64 (también corre en Apple Silicon vía Rosetta)
#   regrow-macos-std           idem, build de campo: motor puro, cero dependencias
#   regrow-linux               Linux x86_64 estático (musl): vale en cualquier distro
#   regrow-linux-std           idem, build de campo
#   regrow-windows-x64.exe     Windows 10/11 x64, un solo archivo
#   regrow-windows-x64-std.exe idem, build de campo
#
# Los nombres lisos llevan la interfaz viva (única dependencia directa:
# crossterm). Los gemelos «-std» se compilan con --no-default-features: solo
# la biblioteca estándar, sin crates — el build recomendado para una máquina
# de rescate, donde menos capas entre tú y el medio es más seguridad.
#
# Requisitos opcionales (quien no los tenga simplemente no genera ese binario):
#   brew install mingw-w64
#   brew install FiloSottile/musl-cross/musl-cross   (o, en su lugar:
#   brew install zig && cargo install cargo-zigbuild — enlaza el mismo
#   binario estático musl sin construir una toolchain cruzada desde fuente)
#
# Uso: scripts/dist.sh [--with-arm64]   (el flag añade regrow-macos-arm64 y
# su gemelo -std, ambos nativos Apple Silicon)
set -euo pipefail
cd "$(dirname "$0")/.."
out=build/dist
mkdir -p "$out"

# build <nombre-salida> <target|vacío> [flags de variante]
build() {
    local name=$1 target=$2
    shift 2
    if [[ -n "$target" ]]; then
        cargo build --release --target "$target" "$@"
        local src="build/$target/release/regrow"
        [[ "$target" == *windows* ]] && src="$src.exe"
        cp "$src" "$out/$name"
    else
        cargo build --release "$@"
        cp build/release/regrow "$out/$name"
    fi
    echo "-> $out/$name"
}

# macOS (Intel): interfaz viva y build de campo
build regrow-macos ""
build regrow-macos-std "" --no-default-features

# macOS Apple Silicon nativo (opcional)
if [[ "${1:-}" == "--with-arm64" ]]; then
    build regrow-macos-arm64 aarch64-apple-darwin
    build regrow-macos-arm64-std aarch64-apple-darwin --no-default-features
fi

# Linux estático con musl (sin atarse a la glibc de la máquina de build).
# Vía clásica: musl-cross. Alternativa equivalente: cargo-zigbuild (zig trae
# el enlazador cruzado y musl ya construidos).
if command -v x86_64-linux-musl-gcc >/dev/null 2>&1; then
    build regrow-linux x86_64-unknown-linux-musl
    build regrow-linux-std x86_64-unknown-linux-musl --no-default-features
elif command -v cargo-zigbuild >/dev/null 2>&1; then
    cargo zigbuild --release --target x86_64-unknown-linux-musl
    cp build/x86_64-unknown-linux-musl/release/regrow "$out/regrow-linux"
    echo "-> $out/regrow-linux"
    cargo zigbuild --release --target x86_64-unknown-linux-musl --no-default-features
    cp build/x86_64-unknown-linux-musl/release/regrow "$out/regrow-linux-std"
    echo "-> $out/regrow-linux-std"
else
    echo "aviso: sin musl-cross ni cargo-zigbuild; no se genera regrow-linux (ni su gemelo -std)" >&2
    echo "       (brew install FiloSottile/musl-cross/musl-cross, o brew install zig && cargo install cargo-zigbuild)" >&2
fi

# Windows vía mingw-w64
if command -v x86_64-w64-mingw32-gcc >/dev/null 2>&1; then
    build regrow-windows-x64.exe x86_64-pc-windows-gnu
    build regrow-windows-x64-std.exe x86_64-pc-windows-gnu --no-default-features
else
    echo "aviso: sin mingw-w64; no se genera regrow-windows-x64.exe (ni su gemelo -std)" >&2
fi

echo
ls -lh "$out"
echo
echo "para colgarlos en un Release (cuando el autor lo apruebe):"
echo "  gh release create vX.Y.Z $out/*"
