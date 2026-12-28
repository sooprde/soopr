"""Build tiny native release stand-ins for staged installation tests."""
from pathlib import Path
import subprocess
import tomllib

VERSION = tomllib.loads((Path(__file__).resolve().parents[1] / "Cargo.toml").read_text())["workspace"]["package"]["version"]


def binary(path, version=VERSION):
    source = f'''#include <stdio.h>
#include <string.h>
int main(int argc, char **argv) {{
    if (argc != 2 || strcmp(argv[1], "--version")) return 1;
    puts("{path.name} {version}");
    return 0;
}}'''
    subprocess.run(["cc", "-x", "c", "-", "-o", path], text=True, input=source, check=True)
