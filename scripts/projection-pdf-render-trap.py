#!/usr/bin/env python3
"""Fail projection tests if PDFium bitmap/render APIs are called (macOS).
Builds a forwarding library in private scratch and verifies the trap first.
"""
import argparse
import os
from pathlib import Path
import shutil
import subprocess
import sys


def run(argv, **kwargs):
    proxy = ["rtk", "run"] if shutil.which("rtk") else []
    return subprocess.run(proxy + list(map(str, argv)), check=True, **kwargs)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--library", type=Path, required=True)
    parser.add_argument("--scratch", type=Path, required=True)
    args = parser.parse_args()
    args.scratch.mkdir(parents=True, exist_ok=True)
    library = args.library.resolve()
    if sys.platform != 'darwin':
        parser.error("render trap currently supports macOS")
    exports = [line.split()[-1].removeprefix("_") for line in run(["nm", "-gU", library], capture_output=True, text=True).stdout.splitlines() if line.split()]
    traps = [name for name in exports if name.startswith("FPDF_Render") or name.startswith("FPDFBitmap_Create") or name in {"FPDFImageObj_GetBitmap", "FPDFImageObj_GetRenderedBitmap", "FPDFTextObj_GetRenderedBitmap"}]
    assert "FPDF_RenderPageBitmap" in traps
    source = args.scratch / "trap.c"
    export = '__attribute__((visibility("default"))) '
    code = "#include <stdlib.h>\n" + "\n".join(export + "void " + name + "(void) { _Exit(86); }" for name in traps)
    source.write_text(code + "\n")
    shim = args.scratch / "libpdfium-trap.dylib"
    run(["clang", "-dynamiclib", "-Wl,-headerpad_max_install_names", source, "-o", shim, "-Wl,-reexport_library," + str(library)])
    run(["install_name_tool", "-change", "./libpdfium.dylib", library, shim])
    run(["codesign", "--force", "--sign", "-", shim])
    child = """import ctypes, sys
pdfium = ctypes.CDLL(sys.argv[1])
pdfium.FPDF_InitLibrary()
pdfium.FPDF_DestroyLibrary()
print("render trap: non-render forwarding control passed", flush=True)
getattr(pdfium, sys.argv[2])()
"""
    proxy = ["rtk", "run"] if shutil.which("rtk") else []
    env = dict(os.environ, VZ_TEST_PDFIUM=str(shim.resolve()), PATH=str(args.scratch.resolve()) + os.pathsep + os.environ["PATH"])
    for name in traps:
        positive = subprocess.run(proxy + [sys.executable, "-c", child, str(shim.resolve()), name], env=env)
        assert positive.returncode == 86, f"render trap positive control failed for {name}: {positive.returncode}"
        print(f"render trap: {name} positive control exited 86", flush=True)
    run(["cargo", "test", "-p", "vz-core", "--lib", "office::projection::v2_tests::projection_pdf_", "--", "--nocapture"], env=env)
    print(f"render trap: {len(traps)} APIs trapped; positive control and PDF projection regressions passed")


if __name__ == "__main__":
    main()
