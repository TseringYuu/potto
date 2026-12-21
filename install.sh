#!/bin/sh
# potto installer for macOS (Apple Silicon / Intel) & Unix environments.
# Zero Node.js or Python required.
#
# Usage:
#   sh install.sh                          # Install latest release binaries + Agent Skills
#   sh install.sh --version v0.6.0         # Install a specific release tag
#   sh install.sh --from-source            # Build potto + potto-runtime from local Cargo repo
#   sh install.sh --skills-only            # Install Agent Skills only (no binary download)
#   sh install.sh --no-skills              # Install binaries only
#   sh install.sh --dir /usr/local/bin     # Custom binary install directory

set -eu

REPO="${POTTO_REPO:-TseringYuu/potto}"
INSTALL_DIR="${POTTO_INSTALL_DIR:-$HOME/.local/bin}"
VERSION=""
FROM_SOURCE=0
SKILLS_ONLY=0
NO_SKILLS=0

while [ $# -gt 0 ]; do
  case "$1" in
    --version)
      shift
      VERSION="${1:?--version requires a tag such as v0.6.0}"
      ;;
    --dir)
      shift
      INSTALL_DIR="${1:?--dir requires a directory path}"
      ;;
    --from-source)
      FROM_SOURCE=1
      ;;
    --skills-only)
      SKILLS_ONLY=1
      ;;
    --no-skills)
      NO_SKILLS=1
      ;;
    -h|--help)
      sed -n '2,12p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      printf 'Unknown option: %s\n' "$1" >&2
      exit 1
      ;;
  esac
  shift
done

SCRIPT_DIR="$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)"

info() { printf '[potto] %s\n' "$*"; }
warn() { printf '[potto] WARN: %s\n' "$*" >&2; }
die()  { printf '[potto] ERROR: %s\n' "$*" >&2; exit 1; }

sha256_file() {
  if command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  elif command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  else
    die "Neither shasum nor sha256sum found; cannot verify download integrity."
  fi
}

install_skills() {
  src_skills="$SCRIPT_DIR/skills"
  tmp_skills=""

  if [ ! -d "$src_skills/potto" ]; then
    command -v git >/dev/null 2>&1 || { warn "git not found; skipping Agent Skills install."; return 0; }
    tmp_skills="$(mktemp -d)"
    info "Fetching potto Agent Skills from https://github.com/$REPO ..."
    git clone --depth 1 "https://github.com/$REPO.git" "$tmp_skills/repo" >/dev/null 2>&1 || {
      rm -rf "$tmp_skills"
      warn "Could not clone $REPO for skills; install manually via: npx skills add $REPO"
      return 0
    }
    src_skills="$tmp_skills/repo/skills"
  fi

  installed_any=0
  for target_root in \
    "$HOME/.claude/skills" \
    "$HOME/.codex/skills" \
    "$HOME/.agents/skills" \
    "$HOME/.gemini/antigravity/skills"; do
    parent_dir="$(dirname "$target_root")"
    if [ -d "$parent_dir" ] || [ "$target_root" = "$HOME/.agents/skills" ]; then
      mkdir -p "$target_root"
      for skill_name in potto potto-migrate; do
        if [ -d "$src_skills/$skill_name" ]; then
          rm -rf "$target_root/$skill_name"
          cp -R "$src_skills/$skill_name" "$target_root/$skill_name"
          installed_any=1
        fi
      done
      info "Installed skills (potto, potto-migrate) -> $target_root"
    fi
  done

  if [ -n "$tmp_skills" ]; then
    rm -rf "$tmp_skills"
  fi
  if [ "$installed_any" -eq 0 ]; then
    warn "No skills directory found to install."
  fi
}

install_from_source() {
  command -v cargo >/dev/null 2>&1 || die "Rust toolchain (cargo) not found. Install from https://rustup.rs"
  [ -f "$SCRIPT_DIR/Cargo.toml" ] || die "--from-source must be run from a cloned potto repository."
  info "Building potto + potto-runtime (ultra-lean stub) + official zero-Node plugins (tailwind, sass, vue) from source..."
  (cd "$SCRIPT_DIR" && cargo build --release --bin potto --bin potto-tailwind --bin potto-plugin-vue)
  (cd "$SCRIPT_DIR" && cargo build --release --features plugin-sass --bin potto-plugin-sass)
  os="$(uname -s)"
  if [ "$os" = "Darwin" ]; then
    (cd "$SCRIPT_DIR" && cargo build --release --no-default-features --bin potto-runtime)
  else
    (cd "$SCRIPT_DIR" && cargo build --release --no-default-features --features sqlite-bundled --bin potto-runtime)
  fi
  mkdir -p "$INSTALL_DIR"
  cp "$SCRIPT_DIR/target/release/potto" "$INSTALL_DIR/potto"
  cp "$SCRIPT_DIR/target/release/potto-runtime" "$INSTALL_DIR/potto-runtime"
  cp "$SCRIPT_DIR/target/release/potto-tailwind" "$INSTALL_DIR/potto-tailwind"
  cp "$SCRIPT_DIR/target/release/potto-plugin-sass" "$INSTALL_DIR/potto-plugin-sass"
  cp "$SCRIPT_DIR/target/release/potto-plugin-vue" "$INSTALL_DIR/potto-plugin-vue"
  chmod 755 "$INSTALL_DIR/potto" "$INSTALL_DIR/potto-runtime" "$INSTALL_DIR/potto-tailwind" "$INSTALL_DIR/potto-plugin-sass" "$INSTALL_DIR/potto-plugin-vue"
  info "Installed potto + potto-runtime + potto-tailwind + potto-plugin-sass + potto-plugin-vue -> $INSTALL_DIR"
}

install_from_release() {
  command -v curl >/dev/null 2>&1 || die "curl is required to download release archives."
  os="$(uname -s)"
  arch="$(uname -m)"
  case "$os" in
    Darwin)
      case "$arch" in
        arm64|aarch64) target="aarch64-apple-darwin" ;;
        x86_64)        target="x86_64-apple-darwin" ;;
        *) die "Unsupported macOS architecture: $arch" ;;
      esac
      ;;
    *)
      die "Prebuilt binaries currently target macOS and Windows. On $os, clone the repo and run: sh install.sh --from-source"
      ;;
  esac

  if [ -z "$VERSION" ]; then
    info "Resolving latest release tag for $REPO..."
    VERSION="$(curl -fsSL "https://api.github.com/repos/$REPO/releases/latest" \
      | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)"
    if [ -z "$VERSION" ]; then
      if [ -f "$SCRIPT_DIR/Cargo.toml" ] && command -v cargo >/dev/null 2>&1; then
        warn "No published GitHub Release found yet; falling back to --from-source."
        install_from_source
        return 0
      fi
      die "No GitHub Release found for $REPO yet. Clone the repo and run: sh install.sh --from-source"
    fi
  fi

  archive="potto-${VERSION}-${target}.tar.gz"
  base_url="https://github.com/$REPO/releases/download/${VERSION}"
  tmp_dir="$(mktemp -d)"
  trap 'rm -rf "$tmp_dir"' EXIT

  info "Downloading $archive ..."
  curl -fsSL "$base_url/$archive" -o "$tmp_dir/$archive"
  if curl -fsSL "$base_url/SHA256SUMS.txt" -o "$tmp_dir/SHA256SUMS.txt" 2>/dev/null; then
    expected="$(awk -v f="$archive" '$2 == f || $2 == "*"f {print $1}' "$tmp_dir/SHA256SUMS.txt" | head -n 1)"
    if [ -n "$expected" ]; then
      actual="$(sha256_file "$tmp_dir/$archive")"
      [ "$actual" = "$expected" ] || die "SHA-256 mismatch for $archive (expected $expected, got $actual)"
      info "SHA-256 verified: $actual"
    fi
  fi

  tar -xzf "$tmp_dir/$archive" -C "$tmp_dir"
  mkdir -p "$INSTALL_DIR"
  cp "$tmp_dir/potto" "$INSTALL_DIR/potto"
  cp "$tmp_dir/potto-runtime" "$INSTALL_DIR/potto-runtime"
  chmod 755 "$INSTALL_DIR/potto" "$INSTALL_DIR/potto-runtime"
  for plugin_bin in potto-tailwind potto-plugin-sass potto-plugin-vue; do
    if [ -f "$tmp_dir/$plugin_bin" ]; then
      cp "$tmp_dir/$plugin_bin" "$INSTALL_DIR/$plugin_bin"
      chmod 755 "$INSTALL_DIR/$plugin_bin"
    fi
  done
  info "Installed potto ${VERSION} + potto-runtime (+ bundled plugins) -> $INSTALL_DIR"

  # Optionally cache Windows runtime stub for macOS -> Windows cross-packing if published
  win_stub="potto-runtime-${VERSION}-x86_64-pc-windows-msvc.exe"
  cache_dir="$HOME/Library/Caches/potto/runtimes"
  if curl -fsSL "$base_url/$win_stub" -o "$tmp_dir/$win_stub" 2>/dev/null; then
    if [ -f "$tmp_dir/SHA256SUMS.txt" ]; then
      win_expected="$(awk -v f="$win_stub" '$2 == f || $2 == "*"f {print $1}' "$tmp_dir/SHA256SUMS.txt" | head -n 1)"
      if [ -n "$win_expected" ]; then
        win_actual="$(sha256_file "$tmp_dir/$win_stub")"
        [ "$win_actual" = "$win_expected" ] || die "SHA-256 mismatch for $win_stub (expected $win_expected, got $win_actual)"
      fi
    fi
    mkdir -p "$cache_dir"
    cp "$tmp_dir/$win_stub" "$cache_dir/potto-runtime-windows-x64.exe"
    info "Cached Windows cross-pack stub -> $cache_dir/potto-runtime-windows-x64.exe"
  fi
}

if [ "$SKILLS_ONLY" -eq 0 ]; then
  if [ "$FROM_SOURCE" -eq 1 ]; then
    install_from_source
  else
    install_from_release
  fi
fi

if [ "$NO_SKILLS" -eq 0 ]; then
  install_skills
fi

case ":$PATH:" in
  *":$INSTALL_DIR:"*) ;;
  *)
    if [ "$SKILLS_ONLY" -eq 0 ]; then
      info "Add $INSTALL_DIR to your PATH (e.g. in ~/.zshrc):"
      printf '  export PATH="%s:$PATH"\n' "$INSTALL_DIR"
    fi
    ;;
esac

info "Done! Run 'potto --help' to get started."
