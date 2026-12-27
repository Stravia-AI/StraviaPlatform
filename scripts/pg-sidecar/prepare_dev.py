"""Stage PostgreSQL 18 launchers for native Cargo debug builds."""

import os
from pathlib import Path
import re
import shlex
import shutil
import stat
import subprocess
import tempfile


def launcher(name: str, destinations: list[Path]) -> str:
    hint = f"Provide PostgreSQL 18 ({name}) via devenv or PATH."
    found = shutil.which(name)
    if not found:
        raise SystemExit(f"Missing {name}. {hint}")
    program = Path(found).resolve(strict=True)
    if any(program == directory / name for directory in destinations):
        raise SystemExit(f"Refusing recursive launcher {program}. {hint}")
    result = subprocess.run([program, "--version"], capture_output=True, text=True,
                            env={**os.environ, "LC_ALL": "C"})
    if result.returncode or not re.match(rf"^{name} \(PostgreSQL\) 18(?:\.\d+)?(?:\s|$)", result.stdout):
        raise SystemExit(f"Not a working PostgreSQL 18 executable: {program}. {hint}")
    return f'#!/bin/sh\nexec {shlex.quote(str(program))} "$@"\n'


def install(path: Path, content: str) -> None:
    if not path.is_symlink() and path.exists():
        if not path.is_file():
            raise SystemExit(f"Expected regular file: {path}")
        if stat.S_IMODE(path.stat().st_mode) == 0o755 and path.read_bytes() == content.encode():
            return
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as stream:
        temporary = Path(stream.name)
        try:
            stream.write(content.encode())
            stream.flush()
            temporary.chmod(0o755)
            temporary.replace(path)
        finally:
            temporary.unlink(missing_ok=True)


def main() -> None:
    if os.name != "posix":
        raise SystemExit("PG launchers require POSIX. On Windows stage the native pg18 runtime instead.")
    target = Path(os.environ.get("CARGO_TARGET_DIR") or "target").resolve()
    destinations = [target / "lib/stravia/pg18/bin", target / "debug/pg18/bin"]
    scripts = {name: launcher(name, destinations) for name in ("postgres", "initdb", "pg_ctl")}
    for directory in destinations:
        current = target
        for part in directory.relative_to(target).parts:
            current /= part
            if current.is_symlink():
                raise SystemExit(f"Refusing symlink in PostgreSQL runtime directory: {current}")
            current.mkdir(parents=True, exist_ok=True)
        for name, content in scripts.items():
            install(directory / name, content)


if __name__ == "__main__":
    main()
