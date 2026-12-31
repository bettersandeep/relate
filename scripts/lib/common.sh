#!/usr/bin/env bash
# Shared helpers for repo scripts (disk telemetry, CI plumbing, file
# checksums). Source this file from a script that has resolved the repo
# root, e.g.:
#   REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
#   source "$REPO/scripts/lib/common.sh"
# The bodies are POSIX sh, so /bin/sh harnesses source it with `.` too
# (scripts/tests/test_install_sh.sh).
# Do not paste copies of these helpers into callers.

# Free megabytes on the / filesystem (POSIX df, megabyte units).
free_mb() {
  df -Pm / | awk 'NR == 2 { print $4 }'
}

# Append one preformatted message line to $GITHUB_STEP_SUMMARY when the
# variable is set (local runs have no summary file). The caller owns the
# message text and format; this helper owns the guard + append mechanics.
step_summary_append() {
  if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
    printf '%s\n' "$1" >> "$GITHUB_STEP_SUMMARY"
  fi
}

# The python interpreter a fallback path uses: python3 where it exists,
# else python. The one resolution — the digest fallback below and an
# installer's zip unpack both call it, so neither forks the policy.
python_interpreter() {
  if command -v python3 >/dev/null 2>&1; then
    echo python3
  else
    echo python
  fi
}

# host_key — the host as `OS-ARCH`, from `uname -s -m` (the one spelling
# of that vocabulary the installers share): OS is linux, darwin or
# windows (MINGW*/MSYS*/CYGWIN*), ARCH is x86_64, aarch64 or armv7
# (amd64 -> x86_64, arm64 -> aarch64, armv7l -> armv7). A host outside
# that vocabulary prints nothing and returns 1; each installer keeps only
# its per-project asset map over the key and owns its own refusal text
# (host_refuse names the common one).
host_key() {
  local os arch
  case "$(uname -s)" in
    Linux) os=linux ;;
    Darwin) os=darwin ;;
    MINGW* | MSYS* | CYGWIN*) os=windows ;;
    *) return 1 ;;
  esac
  case "$(uname -m)" in
    x86_64 | amd64) arch=x86_64 ;;
    aarch64 | arm64) arch=aarch64 ;;
    armv7l | armv7) arch=armv7 ;;
    *) return 1 ;;
  esac
  printf '%s-%s\n' "$os" "$arch"
}

# host_refuse NAME — the unsupported-host refusal on stderr, naming the
# installer NAME and the raw `uname -s`-`uname -m`; returns 1.
host_refuse() {
  echo "${1}: unsupported platform $(uname -s)-$(uname -m)" >&2
  return 1
}

# ensure_on_path NAME DIR — the installer's last step: NAME was just
# written into DIR, and a later step has to find it by bare name. When
# NAME already resolves on PATH, that is done. When it does not and
# GITHUB_PATH is set (a GitHub Actions step), DIR is appended there so
# every later step resolves NAME. Anywhere else, or when DIR holds no
# executable NAME, the refusal names NAME, DIR and PATH on stderr and the
# status is 1: a binary that installed but cannot be found is a red
# install, not a green one with a "command not found" in the next step.
# (dtolnay/rust-toolchain adds $CARGO_HOME/bin to GITHUB_PATH only when it
# installs rustup itself, so an image that ships rustup leaves it off.)
ensure_on_path() {
  local name=$1 dir=$2
  if command -v "$name" >/dev/null 2>&1; then
    return 0
  fi
  if [ ! -x "$dir/$name" ]; then
    echo "ensure_on_path: $name is not an executable in $dir" >&2
    return 1
  fi
  if [ -n "${GITHUB_PATH:-}" ]; then
    echo "$dir" >>"$GITHUB_PATH"
    echo "ensure_on_path: $dir was not on PATH; appended to GITHUB_PATH for later steps" >&2
    return 0
  fi
  echo "ensure_on_path: $name installed to $dir, which is not on PATH ($PATH); add it" >&2
  return 1
}

# download_verified GITHUB_DOWNLOAD REPO TAG ASSET DEST SIDECAR — download
# the GitHub release asset ASSET of REPO@TAG to DEST through the
# downloader script GITHUB_DOWNLOAD (scripts/github-download.sh; its path
# is the caller's, since these bodies are POSIX sh and cannot resolve a
# sibling's location themselves), fetch the release's SIDECAR checksum
# file, and verify DEST's SHA256 against the digest SIDECAR names. Every
# failure — the asset download, the sidecar download, or the digest — is a
# named refusal on stderr and status 1; the caller keeps only its
# unpack/install arm. The digest policy is sha256_of's, the one helper, and
# the published digest is read with `awk '{print $1}'` (the sidecar's first
# field), the one parse. The sidecar lands beside DEST (inside the caller's
# temp dir) and goes with it.
download_verified() {
  local downloader=$1 repo=$2 tag=$3 asset=$4 dest=$5 sidecar=$6
  local expected actual
  if ! sh "$downloader" --repo "$repo" --tag "$tag" --asset "$asset" -o "$dest"; then
    echo "download-verify: ${repo}@${tag} ${asset}: the download failed" >&2
    return 1
  fi
  if ! sh "$downloader" --repo "$repo" --tag "$tag" --asset "$sidecar" -o "$dest.sha256"; then
    echo "download-verify: ${repo}@${tag} ${asset}: the checksum sidecar download failed" >&2
    return 1
  fi
  expected=$(awk '{print $1}' "$dest.sha256")
  actual=$(sha256_of "$dest")
  rm -f "$dest.sha256"
  if [ -z "$expected" ] || [ "$expected" != "$actual" ]; then
    echo "download-verify: ${repo}@${tag} ${asset}: checksum mismatch (want ${expected:-none}, got ${actual:-none})" >&2
    return 1
  fi
  return 0
}

# Bare-hex SHA256 of a file: sha256sum where it exists (Linux, CI
# runners), shasum -a 256 elsewhere (macOS hosts), and a python fallback
# on a host that ships neither coreutils. The shell tools mark an output
# line whose file name carries a backslash or newline with a leading '\'
# before the digest — and the release runners' Windows legs pass
# $RUNNER_TEMP paths (C:\Users\..., backslashes) in through the
# digest-pinned installs — so the file is hashed through stdin, where
# they print a bare '-' as the file name and the marker cannot appear
# (the v1.1.0 windows FFI release job failed its cargo-auditable digest
# pin on exactly that marker). The stdin form's trailing '  -' is cut at
# the first space in the shell — no awk fork, no pipeline — so the
# tool's status is the function's: a failed read yields no output and
# status 1 under any shell, never a pipeline's trailing-command 0.
# The body is a subshell (`( … )`, POSIX): its scratch `digest` is
# local to the call, so a sourcing caller that owns a `digest` variable
# is not clobbered, and `return 1` still ends the call with status 1.
# distribution/install.sh keeps its own inline resolution — it is a
# piped curl|sh installer and cannot source repo files.
sha256_of() (
  if command -v sha256sum >/dev/null 2>&1; then
    digest=$(sha256sum < "$1") || return 1
  elif command -v shasum >/dev/null 2>&1; then
    digest=$(shasum -a 256 < "$1") || return 1
  else
    # No shell digest tool: the one python fallback, so an installer
    # never forks this policy to carry its own. The interpreter reads
    # the path from argv, so a name spelling cannot confuse it either.
    digest=$(
      "$(python_interpreter)" -c 'import hashlib,sys; print(hashlib.sha256(open(sys.argv[1],"rb").read()).hexdigest())' "$1"
    ) || return 1
  fi
  printf '%s\n' "${digest%% *}"
)
