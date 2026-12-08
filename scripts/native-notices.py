"""Append native library notices to the generated Rust and UI notice artifact."""
import argparse
import hashlib
import importlib.metadata
import json
from pathlib import Path

root = Path(__file__).resolve().parents[1]
print('\nModel Context Protocol schemas (dual-era bridge validation):')
print((root / 'crates/vz-mcp/schema/PIN.md').read_text())
print((root / 'crates/vz-mcp/schema/LICENSE').read_text())
print('\nllama.cpp 244641955f6146f7e8474afff7772d427593a534\n')
print((root / 'docs/phase0/llama-cpp-LICENSE.txt').read_text())
pdfium = root / '.assets/pdfium'
for path in [pdfium / 'LICENSE', *sorted((pdfium / 'licenses').iterdir())]:
    if path.is_file():
        print(f'\nPDFium chromium/8111: {path.relative_to(pdfium)}\n')
        data = path.read_bytes()
        try: text = data.decode('utf-8')
        except UnicodeDecodeError: text = data.decode('latin-1')
        print(text)
print('\nProvisional model licences and source notices:')
print((root / 'spike/fixtures/models.json').read_text())

print('\nInstalled-app test model licences and source notices:')
print((root / 'spike/fixtures/models.tiers.json').read_text())

print('\nRelease model licences and source notices:')
print((root / 'spike/fixtures/models.release.json').read_text())
for path in sorted((root / 'docs/phase0/model-licenses').glob('*.txt')):
    print(f'\n{path.name}\n')
    print(path.read_text())

print('\nPinned model source/distributor NOTICE inventory:')
print((root / 'docs/phase0/model-licenses/inventory.json').read_text())

print('\ntauri-plugin-opener 2.7.2: MIT OR Apache-2.0; Rust dependency licence text is included by cargo-about above.\nhttps://github.com/tauri-apps/plugins-workspace/tree/opener-v2.7.2/plugins/opener')

print("\ncore-foundation-sys 0.8.7: MIT OR Apache-2.0; macOS system date formatter bindings; Rust dependency licence text is included by cargo-about above.\nhttps://github.com/servo/core-foundation-rs")

print("\nEstate mail header and transfer decoding:")
print("mailparse 0.16.1 and quoted_printable 0.5.1: 0BSD. charset 0.1.5: Apache-2.0 OR MIT. data-encoding 2.11.1: MIT.")
print("Full licence text is included in the Rust dependency notices above.")


print("\nEstate raw ZIP and CSV export:")
print("csv (MIT OR Unlicense) encodes and decodes reviewed CSV. regex (MIT OR Apache-2.0) classifies Unicode format characters in the shared formula rule.")
print("Full licence text and locked versions are included in the Rust dependency notices above.")


def print_estate_notices(runtime):
    print("\nOffline estate scan runtime and dependencies")
    print("Astral python-build-standalone CPython 3.12.16+20261026")
    print("https://github.com/astral-sh/python-build-standalone/releases/tag/20261026")
    profile = (runtime / 'models.json').read_bytes()
    print("Selected models:", profile.decode('utf-8').strip())
    print("Model manifest SHA-256:", hashlib.sha256(profile).hexdigest())
    python_notices = runtime / 'python-notices'
    metadata = json.loads((python_notices / 'PYTHON.json').read_text(encoding='utf-8'))
    print("Python distribution licences:", ', '.join(metadata['licenses']))
    licenses = sorted(python_notices.glob('LICENSE.*'))
    if not licenses:
        raise SystemExit('Missing redistributed Python component licences.')
    for path in licenses:
        print(f'\n{path.name}\n')
        print(path.read_text(encoding='utf-8', errors='replace'))

    site_packages = runtime / 'python/lib/python3.12/site-packages'
    distributions = {dist.metadata['Name'].lower().replace('-', '_'): dist
                     for dist in importlib.metadata.distributions(path=[str(site_packages)])}
    models = json.loads((runtime / 'models.json').read_text(encoding='utf-8'))
    families = {'en': 'en_core_web', 'de': 'de_core_news', 'fr': 'fr_core_news', 'nl': 'nl_core_news'}
    model_names = {f'{families[lang]}_{size}' for lang, size in models.items()}
    for line in (root / 'scripts/estate-presidio/requirements.lock').read_text(encoding='utf-8').splitlines():
        if not line or line.startswith('#'):
            continue
        name, _, spec = line.partition(' @ ')
        package = name.lower().replace('-', '_')
        if '/explosion/spacy-models/' in spec and package not in model_names:
            continue
        if package not in distributions:
            raise SystemExit(f'Missing licence inventory for locked estate wheel: {name}')
        print(f'\n{name} {distributions[package].version}\n{spec}')
    for name in sorted(distributions):
        dist = distributions[name]
        licenses = sorted({path for path in (dist.files or []) if path.name.lower().startswith(
            ('license', 'licence', 'copying', 'notice', 'authors')) and dist.locate_file(path).is_file()})
        if name == 'presidio_analyzer':
            print('\nPresidio 2.2.366 upstream licence\n')
            print((python_notices / 'Presidio-LICENSE').read_text(encoding='utf-8'))
            continue
        if not licenses:
            raise SystemExit(f'Missing redistributed licence text for {name}.')
        print(f'\n{name} {dist.version}\n')
        for path in licenses:
            print(f'\n{path}\n')
            print(dist.locate_file(path).read_text(encoding='utf-8', errors='replace'))


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('--estate-runtime', type=Path)
    args = parser.parse_args()
    if args.estate_runtime:
        print_estate_notices(args.estate_runtime.resolve())
