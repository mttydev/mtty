"""Choose expensive CI checks from the paths changed by a PR or push."""
import os
import re
import subprocess

VERSION_LINE_RE = re.compile(r'^[+-]version = "\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?"$')
WORKSPACE_NAME_RE = re.compile(r'^ name = "mtty-[a-z0-9-]+"$')


def _diff_changed_lines(diff_text):
    lines = []
    for line in diff_text.splitlines():
        if line.startswith(("+++", "---", "@@", "diff ", "index ")):
            continue
        if line.startswith(("+", "-")):
            lines.append(line)
    return lines


def is_version_bump_only(paths, cargo_toml_diff, cargo_lock_diff):
    """True when a PR/push only bumps workspace version numbers and release notes."""
    if not paths:
        return False
    allowed = all(
        path in ("Cargo.toml", "Cargo.lock")
        or (path.startswith("docs/releases/") and path.endswith(".md"))
        for path in paths
    )
    if not allowed or not any(path in ("Cargo.toml", "Cargo.lock") for path in paths):
        return False
    if "Cargo.toml" in paths:
        changed = _diff_changed_lines(cargo_toml_diff)
        if not changed or not all(VERSION_LINE_RE.match(line) for line in changed):
            return False
    if "Cargo.lock" in paths:
        changed = _diff_changed_lines(cargo_lock_diff)
        if not changed or not all(VERSION_LINE_RE.match(line) for line in changed):
            return False
        current_pkg_is_workspace = False
        for line in cargo_lock_diff.splitlines():
            if line.startswith("@@"):
                current_pkg_is_workspace = False
            elif line.startswith(' name = "'):
                current_pkg_is_workspace = bool(WORKSPACE_NAME_RE.match(line))
            elif line.startswith(("+", "-")) and not line.startswith(("+++", "---")):
                if not current_pkg_is_workspace:
                    return False
    return True


def packaging(paths):
    return any(
        path.endswith(("Cargo.toml", "Cargo.lock"))
        or path.startswith(("assets/", "mtty-app/wix/"))
        or path in (
            ".github/workflows/release.yml", "mtty-app/build.rs", "THIRD-PARTY-LICENSES.md",
            "scripts/check-release-ci.py", "scripts/test_release_ci.py", "scripts/package-macos.sh",
            "scripts/check-macos-bundle.py", "scripts/check-windows-icon.py",
            "scripts/build-update-manifest.py", "scripts/render-third-party-licenses.py", "scripts/make-icon.py",
        )
        for path in paths
    )


def classify(paths):
    code = any(not (path.startswith("docs/") or ("/" not in path and path.endswith((".md", ".txt")))) for path in paths)
    dependencies = any(path.endswith(("Cargo.toml", "Cargo.lock")) or path in ("deny.toml", ".github/workflows/ci.yml", "scripts/ci-changes.py") for path in paths)
    render = dependencies or any(path.startswith(("crates/mtty-render/", "crates/mtty-core/", "crates/mtty-graphics/", "crates/mtty-widget/", "crates/mtty-ui/", "crates/mtty-platform/", "mtty-app/", "vendor/", "assets/")) for path in paths)
    perf = dependencies or any(path.startswith(("crates/", "mtty-app/", "mtty-cli/", "vendor/", "benches/", ".cargo/")) or path == "scripts/check-perf-baseline.py" for path in paths)
    return {"code": code, "dependencies": dependencies, "render": render, "perf": perf}


if __name__ == "__main__":
    event = os.environ["EVENT_NAME"]
    base = os.environ.get("BASE_SHA", "")
    full = event == "schedule" or (event == "workflow_dispatch" and os.environ.get("FULL", "true") == "true") or not base or set(base) == {"0"}
    revisions = [f"{base}...{os.environ['HEAD_SHA']}"] if event == "pull_request" else [base, os.environ.get("HEAD_SHA", "HEAD")]
    paths = [] if full else [path for path in subprocess.check_output(["git", "diff", "--name-only", "-z", *revisions], text=True).split("\0") if path]
    if not full and paths and all(
        path in ("Cargo.toml", "Cargo.lock")
        or (path.startswith("docs/releases/") and path.endswith(".md"))
        for path in paths
    ):
        toml_diff = subprocess.check_output(["git", "diff", "-U2", *revisions, "--", "Cargo.toml"], text=True) if "Cargo.toml" in paths else ""
        lock_diff = subprocess.check_output(["git", "diff", "-U2", *revisions, "--", "Cargo.lock"], text=True) if "Cargo.lock" in paths else ""
        if is_version_bump_only(paths, toml_diff, lock_diff):
            flags = {"code": True, "dependencies": False, "render": False, "perf": False, "packaging": False}
        else:
            flags = classify(paths)
            flags["packaging"] = packaging(paths)
    else:
        flags = {key: True for key in ("code", "dependencies", "render", "perf")} if full else classify(paths)
        flags["packaging"] = full or packaging(paths)
    for key, value in flags.items():
        print(f"{key}={str(value).lower()}")
