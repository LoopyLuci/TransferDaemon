#!/usr/bin/env python3
"""TransferDaemon's local CI: what a change must pass before it is pushed, run on this machine.

    python ci/pipeline.py --fast            what the pre-push hook runs (the stages marked * below)
    python ci/pipeline.py                   every stage
    python ci/pipeline.py --only core-sync  one stage (repeat --only for more)
    python ci/pipeline.py --keep-going      run the later stages even after a failure
    git config core.hooksPath .githooks     turn the hook on (skip once: git push --no-verify)

GitHub Actions is not used: this script is the check. It covers what the files under .github/workflows list.

Stages:
  preflight  *  cargo, rustfmt, clippy and git work here; free disk space
  core-sync  *  the committed core files (core.manifest) equal Transferd's main, read from a local Transferd clone
  fmt        *  cargo fmt --check, reported but not failing (the repo-wide sweep is pending)
  clippy     *  cargo clippy --workspace --all-features -- -D warnings      (this also does `cargo check`)
  test       *  cargo test --workspace --all-features
  harbor     *  harbor/: fmt, check, clippy, test (--fast runs it only when the push touches harbor/)
  python     *  python/tests, including interop with the Rust reference (Python 3.11)
  typescript *  typescript tests, including interop
  build         cargo build --release --workspace
  bench         cargo bench --workspace
  pentest       cargo run --release -p transferd-pentest -- fuzz 2000000
  fuzz          cargo +nightly fuzz run fuzz_relay_protocol, 120 s (needs cargo-fuzz and nightly)
  audit         cargo audit

Only this machine's platform is built and tested.

Core files: the Transferd clone is $TRANSFERD_CHECKOUT, else the folder `Transferd` beside this repository. Its
origin/main is fetched first; its working tree and branches are not touched. $TRANSFERD_CORE_REF picks another ref.

Tests get their own data folder (TRANSFERD_DATA_DIR=target/ci/data), so they do not touch a daemon installed here.
Cargo runs 6 jobs at once (CARGO_BUILD_JOBS changes that) and, to save disk, without debug info or incremental data
(CARGO_PROFILE_DEV_DEBUG and CARGO_INCREMENTAL change that). Logs are in target/ci/. Python 3.9+, standard library only.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
OUT = ROOT / "target" / "ci"
# The workspace is the repository root. Branches from before the shared core keep it in transferdaemon/.
WS = ROOT if (ROOT / "Cargo.toml").is_file() else ROOT / "transferdaemon"
SHARED_CORE = WS == ROOT
EXE = ".exe" if os.name == "nt" else ""
FAST = ["preflight", "core-sync", "fmt", "clippy", "test", "harbor", "python", "typescript"]
# A git hook points these at its repository. Git run in another repository, and tests, must not inherit them.
GIT_VARIABLES = ("GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR", "GIT_OBJECT_DIRECTORY",
                 "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_PREFIX")
# Never core files, as in scripts/sync-core.sh.
GENERATED = {"target", "node_modules", "dist", "__pycache__", ".pytest_cache"}

LOG = OUT / f"{time.strftime('%Y%m%d-%H%M%S')}-{os.getpid()}.log"
fast_run = False


class Failed(Exception):
    pass


def environment(extra: dict | None = None) -> dict:
    env = {k: v for k, v in os.environ.items() if k not in GIT_VARIABLES}
    env.setdefault("CARGO_BUILD_JOBS", "6")
    # Neither changes what passes. With them a debug build of this workspace takes many GB more.
    env.setdefault("CARGO_PROFILE_DEV_DEBUG", "0")
    env.setdefault("CARGO_INCREMENTAL", "0")
    env.update({"CARGO_TERM_COLOR": "never", "CARGO_TERM_PROGRESS_WHEN": "never", "RUSTFLAGS": "-D warnings",
                "PYTHONUTF8": "1", "TRANSFERD_DATA_DIR": str(OUT / "data")})
    env.update(extra or {})
    return env


def run(cmd: list, cwd: Path = WS, env: dict | None = None, timeout: float = 5400) -> int:
    """Run one command with its output in the log. On a timeout the whole process tree is killed."""
    env = environment(env)
    with open(LOG, "a", encoding="utf-8", errors="replace") as out:
        out.write(f"\n$ {subprocess.list2cmdline(cmd)}\n  in {cwd}\n")
        out.flush()
        program = shutil.which(cmd[0], path=env.get("PATH"))
        if program is None:
            out.write(f"not found on PATH: {cmd[0]}\n")
            return 127
        p = subprocess.Popen([program, *cmd[1:]], cwd=cwd, env=env, stdin=subprocess.DEVNULL, stdout=out,
                             stderr=subprocess.STDOUT, start_new_session=os.name != "nt")
        try:
            return p.wait(timeout=timeout)
        except (subprocess.TimeoutExpired, KeyboardInterrupt) as stop:
            if os.name == "nt":
                subprocess.run(["taskkill", "/PID", str(p.pid), "/T", "/F"], capture_output=True)
            else:
                os.killpg(p.pid, 9)
            p.wait()
            if isinstance(stop, KeyboardInterrupt):
                raise
            out.write(f"\ntimed out after {timeout:.0f}s\n")
            return 124


def sh(cmd: list, cwd: Path = WS, env: dict | None = None, timeout: float = 5400) -> None:
    code = run(cmd, cwd, env, timeout)
    if code != 0:
        raise Failed(f"`{' '.join(cmd[:4])}` exited with {code}")


def git(repo: Path, *args: str, timeout: float = 120) -> tuple[int, str]:
    try:
        done = subprocess.run(["git", *args], cwd=repo, env=environment(), capture_output=True, text=True,
                              encoding="utf-8", errors="replace", timeout=timeout)
    except (OSError, subprocess.TimeoutExpired) as error:
        return 1, str(error)
    return done.returncode, done.stdout if done.returncode == 0 else done.stderr


def target_dir() -> Path:
    return Path(os.environ.get("CARGO_TARGET_DIR") or WS / "target")


def digest(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


# ----- stages: each returns None when it passes, ("skip" or "warn", why), or raises Failed -------------------


def preflight():
    for cmd in (["cargo", "--version"], ["cargo", "fmt", "--version"], ["cargo", "clippy", "--version"],
                ["git", "rev-parse", "HEAD"]):
        sh(cmd, cwd=ROOT, timeout=120)
    free = shutil.disk_usage(ROOT).free / 1e9
    if free < 2:
        raise Failed(f"only {free:.1f} GB free on this drive")
    if free < 10:
        return "warn", f"only {free:.1f} GB free; a build from nothing can need more"
    return None


def core_files(repo: Path, ref: str, entries: list) -> dict:
    """Path to blob id for every committed file under the manifest's entries."""
    code, out = git(repo, "ls-tree", "-r", "-z", "--full-tree", ref, "--", *entries)
    if code != 0:
        raise Failed(f"git ls-tree {ref} failed in {repo}: {out.strip()}")
    files = {}
    for item in filter(None, out.split("\0")):
        info, path = item.split("\t", 1)
        if not any(part in GENERATED or part.endswith(".egg-info") for part in path.split("/")[:-1]):
            files[path] = info.split()[2]
    return files


def core_sync():
    if not SHARED_CORE:
        return "skip", "this branch keeps the workspace in transferdaemon/: it predates the shared core"
    code, common = git(ROOT, "rev-parse", "--path-format=absolute", "--git-common-dir")
    beside = Path(common.strip()).parent.parent if code == 0 else ROOT.parent     # also right from a worktree
    clone = Path(os.environ.get("TRANSFERD_CHECKOUT") or beside / "Transferd")
    if not clone.is_dir() or git(clone, "rev-parse", "--git-dir")[0] != 0:
        raise Failed(f"no Transferd clone at {clone}: clone it there or set TRANSFERD_CHECKOUT")
    ref = os.environ.get("TRANSFERD_CORE_REF", "")
    stale = ""
    if not ref:
        ref = "origin/main"
        if git(clone, "fetch", "--quiet", "--no-tags", "origin", "main")[0] != 0:
            stale = "the fetch failed, so this is the last fetched origin/main"
    code, manifest = git(clone, "show", f"{ref}:core.manifest")
    if code != 0:
        raise Failed(f"cannot read core.manifest at {ref} in {clone}: {manifest.strip()}")
    entries = [line.strip() for line in manifest.splitlines() if line.strip() and not line.strip().startswith("#")]
    theirs = core_files(clone, ref, entries)
    absent = [e for e in entries if e not in theirs and not any(p.startswith(e + "/") for p in theirs)]
    if absent:
        raise Failed(f"manifest entries missing from Transferd {ref}: {', '.join(absent)}")
    ours = core_files(ROOT, "HEAD", entries)
    differ = [f"differs or missing: {p}" for p in sorted(theirs) if ours.get(p) != theirs[p]]
    differ += [f"not in Transferd:   {p}" for p in sorted(ours) if p not in theirs]
    commit = git(clone, "rev-parse", "--short", ref)[1].strip()
    with open(LOG, "a", encoding="utf-8") as out:
        out.write(f"\ncore-sync: HEAD against Transferd {ref} ({commit}), {len(theirs)} core files. {stale}\n")
        out.write("".join(line + "\n" for line in differ))
    if differ:
        raise Failed(f"{len(differ)} core files differ from Transferd {ref} ({commit}). Fix: put the Transferd clone "
                     f"on an up-to-date main, then run scripts/sync-core.sh <that clone>")
    return ("warn", stale) if stale else None


def fmt():
    if run(["cargo", "fmt", "--all", "--", "--check"], timeout=600) != 0:
        return "warn", "some files are not rustfmt-clean (not failing: the sweep is pending)"
    return None


def clippy():
    sh(["cargo", "clippy", "--workspace", "--all-features", "--", "-D", "warnings"])


def test():
    sh(["cargo", "test", "--workspace", "--all-features"])


def touches(folder: str) -> bool:
    """Whether the push (or the working tree) changes anything under `folder`. True when that cannot be told."""
    if git(ROOT, "status", "--porcelain", "--", folder)[1].strip():
        return True
    for base in ("@{upstream}", "origin/main"):
        code, out = git(ROOT, "diff", "--name-only", f"{base}...HEAD", "--", folder)
        if code == 0:
            return bool(out.strip())
    return True


def harbor():
    folder = ROOT / "harbor"
    if not (folder / "Cargo.toml").is_file():
        return "skip", "no harbor/ here"
    if fast_run and not touches("harbor"):
        return "skip", "the push does not touch harbor/"
    for args in (["fmt", "--all", "--", "--check"], ["check", "--workspace", "--all-targets"],
                 ["clippy", "--workspace", "--all-targets", "--", "-D", "warnings"], ["test", "--workspace"]):
        sh(["cargo", *args], cwd=folder)
    return None


def interop_env() -> dict:
    sh(["cargo", "build", "-p", "transferd-overlay", "--example", "interop_peer"])
    sh(["cargo", "build", "-p", "relayd", "--bin", "relayd"])
    debug = target_dir() / "debug"
    return {"TRANSFERD_INTEROP_PEER": str(debug / "examples" / f"interop_peer{EXE}"),
            "TRANSFERD_RELAYD": str(debug / f"relayd{EXE}")}


def python_311() -> list | None:
    # 3.11 is the version the workflow pinned. On Windows, 3.13 hangs in one overlay test.
    for command in (["py", "-3.11"], ["python3.11"], ["python3"], ["python"]):
        try:
            done = subprocess.run([*command, "-c", "import sys; print('%d.%d' % sys.version_info[:2])"],
                                  capture_output=True, text=True, timeout=60)
        except (OSError, subprocess.TimeoutExpired):
            continue
        if done.returncode == 0 and done.stdout.strip() == "3.11":
            return command
    return None


def python():
    project = ROOT / "python" / "pyproject.toml"
    if not project.is_file():
        return "skip", "no python/ package here"
    interpreter = python_311()
    if interpreter is None:
        raise Failed("needs Python 3.11 (`py -3.11` or `python3.11`)")
    venv = OUT / "venv-python"
    exe = venv / ("Scripts/python.exe" if os.name == "nt" else "bin/python")
    if not exe.exists():
        sh([*interpreter, "-m", "venv", str(venv)], cwd=ROOT, timeout=600)
    stamp = venv / ".ci-stamp"
    if not stamp.exists() or stamp.read_text(encoding="utf-8") != digest(project):
        sh([str(exe), "-m", "pip", "install", "--quiet", "-e", "python[test]"], cwd=ROOT, timeout=900)
        stamp.write_text(digest(project), encoding="utf-8")
    sh([str(exe), "-m", "pytest", "python/tests", "-q"], cwd=ROOT, env=interop_env(), timeout=1800)
    return None


def typescript():
    lock = ROOT / "typescript" / "package-lock.json"
    if not lock.is_file():
        return "skip", "no typescript/ package here"
    if not shutil.which("npm"):
        return "skip", "needs Node.js with npm"
    stamp = ROOT / "typescript" / "node_modules" / ".ci-stamp"
    if not stamp.exists() or stamp.read_text(encoding="utf-8") != digest(lock):
        sh(["npm", "--prefix", "typescript", "ci"], cwd=ROOT, timeout=900)
        stamp.write_text(digest(lock), encoding="utf-8")
    sh(["npm", "--prefix", "typescript", "test"], cwd=ROOT, env=interop_env(), timeout=1800)
    return None


def build():
    sh(["cargo", "build", "--release", "--workspace"])


def bench():
    sh(["cargo", "bench", "--workspace"])


def pentest():
    sh(["cargo", "run", "--release", "-p", "transferd-pentest", "--", "fuzz", "2000000"])


def asan_environment() -> dict:
    """Windows: the fuzz program loads MSVC's AddressSanitizer DLL, so its folder must be on PATH."""
    vswhere = Path(os.environ.get("ProgramFiles(x86)", "")) / "Microsoft Visual Studio/Installer/vswhere.exe"
    if os.name != "nt" or not vswhere.is_file():
        return {}
    found = subprocess.run([str(vswhere), "-latest", "-products", "*", "-find",
                            "VC/Tools/MSVC/*/bin/Hostx64/x64/clang_rt.asan_dynamic-x86_64.dll"],
                           capture_output=True, text=True, timeout=60).stdout
    dlls = [Path(line.strip()) for line in found.splitlines() if line.strip()]
    if not dlls:
        return {}
    newest = max(dlls, key=lambda dll: [int(n) for n in dll.parents[3].name.split(".")])
    return {"PATH": f"{newest.parent}{os.pathsep}{os.environ.get('PATH', '')}"}


def fuzz():
    if not (WS / "fuzz" / "Cargo.toml").is_file():
        return "skip", "no fuzz/ targets here"
    if not shutil.which("cargo-fuzz"):
        return "skip", "cargo-fuzz is not installed: cargo install cargo-fuzz --locked"
    if "nightly" not in subprocess.run(["rustup", "toolchain", "list"], capture_output=True, text=True).stdout:
        return "skip", "no nightly toolchain: rustup toolchain install nightly"
    sh(["cargo", "+nightly", "fuzz", "run", "fuzz_relay_protocol", "--", "-max_total_time=120"],
       env=asan_environment(), timeout=1800)
    return None


def audit():
    if not shutil.which("cargo-audit"):
        return "skip", "cargo-audit is not installed: cargo install cargo-audit --locked"
    sh(["cargo", "audit"], timeout=900)
    return None


STAGES = {"preflight": preflight, "core-sync": core_sync, "fmt": fmt, "clippy": clippy, "test": test,
          "harbor": harbor, "python": python, "typescript": typescript, "build": build, "bench": bench,
          "pentest": pentest, "fuzz": fuzz, "audit": audit}


def main() -> int:
    global fast_run
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--fast", action="store_true")
    ap.add_argument("--only", action="append", choices=list(STAGES))
    ap.add_argument("--keep-going", action="store_true")
    args = ap.parse_args()
    fast_run = args.fast
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(errors="replace")
    OUT.mkdir(parents=True, exist_ok=True)
    wanted = args.only or (FAST if args.fast else list(STAGES))
    results = []
    for name in (n for n in STAGES if n in wanted):
        print(f"=== {name} ===", flush=True)
        before = LOG.stat().st_size if LOG.exists() else 0
        began = time.monotonic()
        try:
            state, note = STAGES[name]() or ("ok", "")
        except Failed as failure:
            state, note = "FAIL", str(failure)
            if LOG.exists():
                with open(LOG, "rb") as f:
                    f.seek(before)
                    tail = f.read().decode("utf-8", errors="replace").splitlines()[-40:]
                print("\n".join("  | " + line for line in tail))
        seconds = round(time.monotonic() - began, 1)
        results.append({"stage": name, "state": state, "note": note, "seconds": seconds})
        print(f"  [{state}] {name} ({seconds}s) {note}".rstrip(), flush=True)
        if state == "FAIL" and (name == "preflight" or not args.keep_going):
            break
    passed = all(r["state"] != "FAIL" for r in results)
    (OUT / "latest.json").write_text(json.dumps({"passed": passed, "log": LOG.name, "stages": results}, indent=1),
                                     encoding="utf-8")
    print("\n" + "\n".join(f"  {r['state']:<5} {r['stage']:<11}{r['seconds']:>8.1f}s  {r['note']}".rstrip()
                           for r in results))
    print(f"\n{'PASSED' if passed else 'FAILED'}  log: {LOG}")
    return 0 if passed else 1


if __name__ == "__main__":
    sys.exit(main())
