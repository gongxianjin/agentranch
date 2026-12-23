"""Build an isolated, hash-bound Windows portable directory and ZIP.

Run after release build, with an approved source inventory and offline cargo metadata.
This script does not build, launch, sign, publish, or install anything. It inspects PE
imports and bundles compiler runtime DLLs only from the explicitly approved directory.
The package must still receive actual relocated/native-window verification.
Python inventories support the cp311 legacy ZIP layout and cp314 installed Lib layout.
"""
from pathlib import Path, PurePosixPath
import argparse
import datetime
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tomllib
import zipfile


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def copy_or_link(source, destination):
    """Hardlink identical bytes when possible; fall back to a plain copy.

    The package verifies every destination hash regardless, so a link cannot
    hide drift. This removes the per-file copy/AV cost for the 1k+ runtime files.
    """
    try:
        os.link(source, destination)
    except OSError:
        shutil.copyfile(source, destination)


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def require_file(path, label):
    require(path.is_file() and not path.is_symlink(), f"Input path missing: {label}: {path}")


def safe_relative(root, relative):
    pure = PurePosixPath(relative)
    require(not pure.is_absolute() and '..' not in pure.parts and '\\' not in relative, 'Unsafe inventory path')
    path = root / relative
    require(path.resolve().is_relative_to(root.resolve()) and path.is_file() and not path.is_symlink(), 'Missing or linked source')
    return path


INVENTORY_IGNORED_DIRS = frozenset({'.git', '.claude', '.superpowers', '__pycache__', 'dist', 'node_modules', 'target'})
INVENTORY_IGNORED_FILES = frozenset({'.test-scripts/note.txt'})


def source_files(root):
    return {
        relative
        for path in root.rglob('*')
        if path.is_file() and not path.is_symlink()
        for relative in (path.relative_to(root).as_posix(),)
        if relative not in INVENTORY_IGNORED_FILES
        and not any(part in INVENTORY_IGNORED_DIRS for part in Path(relative).parts)
    }


def verify_sources(root, files):
    actual = source_files(root)
    expected = set(files)
    if actual != expected:
        missing = sorted(expected - actual)
        unlisted = sorted(actual - expected)
        details = []
        if missing:
            details.append('missing=' + ','.join(missing))
        if unlisted:
            details.append('unlisted=' + ','.join(unlisted))
        require(False, 'Source inventory closure mismatch: ' + '; '.join(details))
    for relative, spec in files.items():
        path = safe_relative(root, relative)
        require(digest(path) == spec['sha256'] and path.stat().st_size == spec['bytes'], 'Source inventory drift: ' + relative)


RUNTIME_SCHEMA = 'ao-windows-python-runtime/1'
EXPECTED_RUNTIME_PLATFORM = 'windows-x86_64'
RUNTIME_CONTRACTS = {
    'cp311-win_amd64': {
        'python_prefix': '3.11.',
        'interpreter_dll': 'python311.dll',
        'required_files': ('python.exe', 'python311.dll', 'python311.zip', 'Lib/site-packages/paramiko/__init__.py'),
    },
    'cp314-win_amd64': {
        'python_prefix': '3.14.',
        'interpreter_dll': 'python314.dll',
        'required_files': ('python.exe', 'python314.dll', 'Lib/site-packages/paramiko/__init__.py'),
    },
}


FORBIDDEN_RUNTIME_NAMES = frozenset({
    'known_hosts', 'id_rsa', 'id_ed25519', 'id_ecdsa', 'private_key',
    'authorized_keys', 'credentials', 'secrets',
})


PROVISIONING_SCHEMA = 'worker-provision-prerequisites/1'
PROVISIONING_ASSET_SCHEMA = 'worker-provision-assets/1'
PROVISIONING_REQUIRED_FILES = ('provisioning-prerequisites.json', 'known_hosts', 'model.pem')
# M3: the shipping package carries both Windows entrypoints plus the isolated
# backend daemon. The daemon is built with `--features daemon`; the other two
# with the default features. Keep this single set as the source of truth for the
# build identity, the on-disk PE checks, and the package record.
PACKAGED_EXECUTABLES = ('agentranch.exe', 'aw-cli.exe', 'agentranchd.exe')


def _provisioning_relative(relative, label):
    require(
        isinstance(relative, str)
        and relative == PurePosixPath(relative).as_posix()
        and not PurePosixPath(relative).is_absolute()
        and relative
        and '..' not in PurePosixPath(relative).parts
        and ':' not in relative
        and '\\\\' not in relative,
        f'Unsafe provisioning {label} path',
    )
    return PurePosixPath(relative)


def _provisioning_file(root, relative, label):
    pure = _provisioning_relative(relative, label)
    path = root / Path(*pure.parts)
    require(path.resolve().is_relative_to(root.resolve()), f'Provisioning {label} escaped bundle')
    require(path.is_file() and not path.is_symlink(), f'Provisioning {label} missing: {relative}')
    return path


def load_provisioning_bundle(bundle_dir, expected_version):
    root = bundle_dir.resolve()
    require(root.is_dir() and not root.is_symlink(), 'Provisioning bundle directory missing')
    descriptor_path = root / 'provisioning-prerequisites.json'
    require_file(descriptor_path, 'provisioning prerequisites descriptor')
    try:
        descriptor = json.loads(descriptor_path.read_text(encoding='utf-8'))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as error:
        raise RuntimeError('Provisioning prerequisites descriptor is invalid') from error
    expected_descriptor = {'schema', 'asset_manifest', 'asset_version', 'known_hosts', 'tls_certificate'}
    require(isinstance(descriptor, dict) and set(descriptor) == expected_descriptor,
            'Provisioning prerequisites descriptor fields mismatch')
    require(descriptor['schema'] == PROVISIONING_SCHEMA, 'Provisioning prerequisites schema mismatch')
    require(descriptor['asset_version'] == expected_version, 'Provisioning asset version mismatch')
    manifest_path = _provisioning_file(root, descriptor['asset_manifest'], 'asset manifest')
    try:
        manifest = json.loads(manifest_path.read_text(encoding='utf-8'))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as error:
        raise RuntimeError('Provisioning asset manifest is invalid') from error
    require(isinstance(manifest, dict) and set(manifest) == {'schema', 'version', 'worker', 'loader'},
            'Provisioning asset manifest fields mismatch')
    require(manifest['schema'] == PROVISIONING_ASSET_SCHEMA and manifest['version'] == expected_version,
            'Provisioning asset manifest version mismatch')
    files = {
        'provisioning-prerequisites.json': descriptor_path,
        descriptor['asset_manifest']: manifest_path,
        descriptor['known_hosts']: _provisioning_file(root, descriptor['known_hosts'], 'known_hosts'),
        descriptor['tls_certificate']: _provisioning_file(root, descriptor['tls_certificate'], 'TLS certificate'),
    }
    require(files['known_hosts'].read_bytes(), 'Provisioning known_hosts is empty')
    certificate = files[descriptor['tls_certificate']].read_bytes()
    require(certificate and b'BEGIN CERTIFICATE' in certificate and b'END CERTIFICATE' in certificate,
            'Provisioning TLS certificate is invalid')
    for name in ('worker', 'loader'):
        entry = manifest[name]
        require(isinstance(entry, dict) and set(entry) == {'path', 'bytes', 'sha256'},
                f'Provisioning {name} asset fields mismatch')
        asset_path = _provisioning_file(root, entry['path'], f'{name} asset')
        expected_sha = entry['sha256']
        require(isinstance(expected_sha, str) and re.fullmatch(r'[0-9a-f]{64}', expected_sha),
                f'Provisioning {name} asset hash is invalid')
        expected_bytes = entry['bytes']
        require(type(expected_bytes) is int and expected_bytes > 0,
                f'Provisioning {name} asset byte count is invalid')
        require(asset_path.stat().st_size == expected_bytes and digest(asset_path) == expected_sha,
                f'provisioning {name} asset hash mismatch')
        files[entry['path']] = asset_path
    copied = {}
    for relative, path in files.items():
        _provisioning_relative(relative, 'file')
        copied[relative] = {
            'source': str(path),
            'package_path': 'tools/' + relative,
            'bytes': path.stat().st_size,
            'sha256': digest(path),
        }
    return {'schema': PROVISIONING_SCHEMA, 'status': 'BUNDLED_HASH_BOUND',
            'version': expected_version, 'files': copied}


LINUX_BIN_ONLY_FILES = frozenset({"src/main.rs", "src/bin/agentranchd.rs"})
LINUX_BIN_ONLY_PREFIXES = ("src/desktop/",)


def linux_worker_sources(source_files):
    """Files that can affect the Linux aw-cli binary.

    The GUI entrypoint, `src/desktop/**` and the daemon binary are separate
    Cargo targets and are not compiled into aw-cli; including them in the
    worker identity would force pointless worker rebuilds for UI-only edits.
    """
    return {
        name: entry for name, entry in source_files.items()
        if name in ('Cargo.toml', 'Cargo.lock')
        or (name.startswith('src/') and name.endswith('.rs')
            and not name.startswith(LINUX_BIN_ONLY_PREFIXES)
            and name not in LINUX_BIN_ONLY_FILES)
    }


def verify_linux_build(input_path, result_path, source_files, provisioning):
    require(input_path is not None and result_path is not None, 'Linux build provenance is required for provisioning assets')
    require_file(input_path, 'Linux build input')
    require_file(result_path, 'Linux build result')
    inputs = json.loads(input_path.read_text(encoding='utf-8'))
    result = json.loads(result_path.read_text(encoding='utf-8'))
    require(result.get('exit') == 0 and result.get('source_unchanged') is True, 'Linux build did not complete against stable source')
    command = inputs.get('command', [])
    require(isinstance(command, list) and '--target' in command
            and command[command.index('--target') + 1:command.index('--target') + 2] == ['x86_64-unknown-linux-gnu.2.35'],
            'Linux build target mismatch')
    recorded = inputs.get('inputs', {})
    require(isinstance(recorded, dict), 'Linux build input inventory is invalid')
    normalized = {name.replace('\\', '/'): entry for name, entry in recorded.items()}
    expected = linux_worker_sources(source_files)
    require(normalized == expected, 'Linux build source mismatch')
    descriptor = json.loads(Path(provisioning['files']['provisioning-prerequisites.json']['source']).read_text(encoding='utf-8'))
    manifest = json.loads(Path(provisioning['files'][descriptor['asset_manifest']]['source']).read_text(encoding='utf-8'))
    worker = provisioning['files'][manifest['worker']['path']]
    built = result.get('worker', {})
    require(isinstance(built, dict) and all(built.get(key) == worker[key] for key in ('bytes', 'sha256')),
            'Linux build worker mismatch')
    return {'status': 'CURRENT_SOURCE_BUILD_BOUND', 'input_sha256': digest(input_path),
            'result_sha256': digest(result_path), 'worker_sha256': worker['sha256'],
            'capability_probe': 'REQUIRED_BY_REMOTE_PREFLIGHT_NOT_RUN_BY_PACKAGER'}


def runtime_file(runtime_dir, relative):
    pure = PurePosixPath(relative)
    require(
        isinstance(relative, str)
        and relative == pure.as_posix()
        and not pure.is_absolute()
        and '..' not in pure.parts
        and ':' not in relative
        and '\\' not in relative
        and all(not part.endswith(('.', ' ')) for part in pure.parts),
        'Unsafe runtime inventory path',
    )
    require(not any(part.lower() in FORBIDDEN_RUNTIME_NAMES for part in pure.parts), 'Forbidden runtime credential path: ' + relative)
    path = runtime_dir / relative
    require(
        path.resolve().is_relative_to(runtime_dir.resolve())
        and path.is_file()
        and not path.is_symlink(),
        'Bundled Python runtime file missing: ' + relative,
    )
    return path


def require_x64_pe(path, label):
    raw = path.read_bytes()
    require(len(raw) >= 90 and raw[:2] == b'MZ', 'Python runtime PE header invalid: ' + label)
    pe_offset = int.from_bytes(raw[60:64], 'little')
    require(pe_offset + 26 <= len(raw) and raw[pe_offset:pe_offset + 4] == b'PE\0\0', 'Python runtime PE header invalid: ' + label)
    require(int.from_bytes(raw[pe_offset + 4:pe_offset + 6], 'little') == 0x8664, 'runtime PE architecture mismatch: ' + label)
    require(int.from_bytes(raw[pe_offset + 24:pe_offset + 26], 'little') == 0x20b, 'runtime PE optional header mismatch: ' + label)


def load_python_runtime(runtime_dir, inventory_path):
    require_file(inventory_path, 'Python runtime inventory')
    require(runtime_dir.is_dir() and not runtime_dir.is_symlink(), 'Input path missing: Python runtime directory: ' + str(runtime_dir))
    inventory = json.loads(inventory_path.read_text(encoding='utf-8'))
    require(inventory.get('schema') == RUNTIME_SCHEMA, 'Unsupported Python runtime inventory schema')
    require(inventory.get('platform') == EXPECTED_RUNTIME_PLATFORM, 'Python runtime platform mismatch')
    abi = inventory.get('abi')
    contract = RUNTIME_CONTRACTS.get(abi)
    require(contract is not None, 'Python runtime ABI mismatch')
    python_version = inventory.get('python_version')
    paramiko_version = inventory.get('paramiko_version')
    require(isinstance(python_version, str) and python_version, 'Python runtime version is required')
    require(python_version.startswith(contract['python_prefix']), 'runtime ABI mismatch: Python version does not match ' + abi)
    require(isinstance(paramiko_version, str) and paramiko_version, 'Paramiko runtime version is required')
    files = inventory.get('files')
    require(isinstance(files, dict) and files, 'Python runtime file inventory is required')
    for relative, spec in files.items():
        path = runtime_file(runtime_dir, relative)
        require(isinstance(spec, dict), 'Python runtime file spec is invalid: ' + relative)
        expected_sha = spec.get('sha256')
        expected_bytes = spec.get('bytes')
        require(isinstance(expected_sha, str) and re.fullmatch(r'[0-9a-f]{64}', expected_sha), 'Python runtime hash is invalid: ' + relative)
        require(isinstance(expected_bytes, int) and expected_bytes >= 0, 'Python runtime byte count is invalid: ' + relative)
        require(isinstance(spec.get('version'), str) and spec['version'], 'Python runtime file version is required: ' + relative)
        require(isinstance(spec.get('license'), str) and spec['license'], 'Python runtime file license is required: ' + relative)
        require(digest(path) == expected_sha and path.stat().st_size == expected_bytes, 'Python runtime inventory drift: ' + relative)
        if relative in ('python.exe', contract['interpreter_dll']):
            require_x64_pe(path, relative)
    for required in contract['required_files']:
        require(required in files, 'Python runtime inventory missing required file: ' + required)
    actual = {
        path.relative_to(runtime_dir).as_posix()
        for path in runtime_dir.rglob('*')
        if path.is_file() and not path.is_symlink()
    }
    require(actual == set(files), 'Python runtime inventory closure mismatch')
    helper = inventory.get('helper')
    require(isinstance(helper, dict) and helper.get('relative') == 'tools/paramiko_gateway.py', 'Python runtime helper contract is invalid')
    require(isinstance(helper.get('sha256'), str) and re.fullmatch(r'[0-9a-f]{64}', helper['sha256']), 'Python runtime helper hash is invalid')
    require(isinstance(helper.get('bytes'), int) and helper['bytes'] >= 0, 'Python runtime helper byte count is invalid')
    require(isinstance(helper.get('version'), str) and helper['version'], 'Python runtime helper version is required')
    require(isinstance(helper.get('license'), str) and helper['license'], 'Python runtime helper license is required')
    provision_helper = inventory.get('provision_helper')
    require(isinstance(provision_helper, dict) and provision_helper.get('relative') == 'tools/paramiko_provision.py', 'Python provisioning helper contract is invalid')
    require(isinstance(provision_helper.get('sha256'), str) and re.fullmatch(r'[0-9a-f]{64}', provision_helper['sha256']), 'Python provisioning helper hash is invalid')
    require(isinstance(provision_helper.get('bytes'), int) and provision_helper['bytes'] >= 0, 'Python provisioning helper byte count is invalid')
    require(isinstance(provision_helper.get('version'), str) and provision_helper['version'], 'Python provisioning helper version is required')
    require(isinstance(provision_helper.get('license'), str) and provision_helper['license'], 'Python provisioning helper license is required')
    session_helper = inventory.get('session_helper')
    if session_helper is not None:
        require(isinstance(session_helper, dict) and session_helper.get('relative') == 'tools/paramiko_session.py', 'Python session helper contract is invalid')
        require(isinstance(session_helper.get('sha256'), str) and re.fullmatch(r'[0-9a-f]{64}', session_helper['sha256']), 'Python session helper hash is invalid')
        require(isinstance(session_helper.get('bytes'), int) and session_helper['bytes'] >= 0, 'Python session helper byte count is invalid')
        require(isinstance(session_helper.get('version'), str) and session_helper['version'], 'Python session helper version is required')
        require(isinstance(session_helper.get('license'), str) and session_helper['license'], 'Python session helper license is required')
    return {
        'schema': RUNTIME_SCHEMA,
        'platform': inventory['platform'],
        'abi': inventory['abi'],
        'python_version': python_version,
        'paramiko_version': paramiko_version,
        'files': {relative: dict(spec) for relative, spec in sorted(files.items())},
        'helper': dict(helper),
        'provision_helper': dict(provision_helper),
        **({'session_helper': dict(session_helper)} if session_helper is not None else {}),
    }


def cargo_context(root):
    manifest = tomllib.loads((root / 'Cargo.toml').read_text(encoding='utf-8'))
    toolchain = tomllib.loads((root / 'rust-toolchain.toml').read_text(encoding='utf-8'))
    return {
        'package_name': manifest['package']['name'],
        'package_version': manifest['package']['version'],
        'toolchain': toolchain['toolchain']['channel'],
        'cargo_lock_sha256': digest(root / 'Cargo.lock'),
        'cargo_toml_sha256': digest(root / 'Cargo.toml'),
        'rust_toolchain_sha256': digest(root / 'rust-toolchain.toml'),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--source-root', type=Path, required=True)
    parser.add_argument('--inventory', type=Path, required=True)
    parser.add_argument('--metadata', type=Path, required=True)
    parser.add_argument('--build-identity', type=Path, required=True)
    parser.add_argument('--binary-dir', '--release-dir', dest='binary_dir', type=Path, required=True)
    parser.add_argument('--profile', choices=('debug', 'release'), required=True)
    parser.add_argument('--output-parent', type=Path, required=True)
    parser.add_argument('--runtime-dir', type=Path, default=Path('C:/msys64/mingw64/bin'))
    parser.add_argument('--python-runtime-dir', type=Path)
    parser.add_argument('--python-runtime-inventory', type=Path)
    parser.add_argument('--provisioning-prerequisites-dir', type=Path)
    parser.add_argument('--linux-build-input', type=Path)
    parser.add_argument('--linux-build-result', type=Path)
    parser.add_argument('--objdump', type=Path, default=Path('C:/msys64/mingw64/bin/objdump.exe'))
    parser.add_argument('--system-dir', type=Path, default=Path('C:/Windows/System32'))
    # Package version defaults to the source tree's Cargo.toml; the override
    # exists only so a fixture test can prove the mismatch gate fires.
    parser.add_argument('--package-version')
    parser.add_argument('--short-name', action='store_true',
                        help='use ar-<version>-<profile>-<digest16> (local fast builds only)')
    args = parser.parse_args()
    root = args.source_root.resolve()
    output_parent = args.output_parent.resolve()
    require('dist' in output_parent.parts, 'Package output must be inside dist')
    output_parent.mkdir(parents=True, exist_ok=True)
    require_file(args.inventory, 'source inventory')
    require_file(args.metadata, 'Cargo metadata')
    require_file(args.build_identity, 'build identity')
    require(args.source_root.is_dir(), f'Input path missing: source root: {args.source_root}')
    require(args.binary_dir.is_dir(), f'Input path missing: binary directory: {args.binary_dir}')
    require(args.runtime_dir.is_dir(), f'Input path missing: runtime directory: {args.runtime_dir}')
    require(args.system_dir.is_dir(), f'Input path missing: system directory: {args.system_dir}')
    require((args.python_runtime_dir is None) == (args.python_runtime_inventory is None), 'Python runtime directory and inventory must be provided together')
    # One version authority for the whole package: the source tree we are
    # packaging. Everything downstream (name, provisioning gate, notes) uses it.
    version = args.package_version or cargo_context(root)['package_version']
    python_runtime = None
    runtime_inventory_sha = None
    if args.python_runtime_dir is not None:
        runtime_inventory_sha = digest(args.python_runtime_inventory)
        python_runtime = load_python_runtime(args.python_runtime_dir, args.python_runtime_inventory)
        python_runtime['inventory_sha256'] = runtime_inventory_sha
        python_runtime['interpreter'] = 'runtime/python/python.exe'
        python_runtime['runtime_verification'] = 'NOT_RUN_BY_PACKAGER'
        python_runtime['rust_transport_wiring'] = 'NOT_IMPLEMENTED_BY_PACKAGER'
    provisioning = None
    if args.provisioning_prerequisites_dir is not None:
        provisioning = load_provisioning_bundle(args.provisioning_prerequisites_dir, version)
    source = json.loads(args.inventory.read_text(encoding='utf-8'))
    files = source['files']
    require(files and all(relative in files for relative in ('Cargo.lock', 'Cargo.toml', 'rust-toolchain.toml', 'packaging/protocol-v1.md', 'README.md')), 'Incomplete source inventory')
    helper_in_inventory = 'tools/paramiko_gateway.py' in files
    verify_sources(root, files)
    if provisioning is not None:
        provisioning['linux_build'] = verify_linux_build(args.linux_build_input, args.linux_build_result, files, provisioning)
    if python_runtime is not None:
        require(helper_in_inventory, 'Bundled Python runtime requires inventory-bound Paramiko helper')
        helper_path = safe_relative(root, 'tools/paramiko_gateway.py')
        helper_spec = python_runtime['helper']
        require(digest(helper_path) == helper_spec['sha256'] and helper_path.stat().st_size == helper_spec['bytes'], 'Python runtime helper identity mismatch')
        provision_helper_path = safe_relative(root, 'tools/paramiko_provision.py')
        provision_helper_spec = python_runtime['provision_helper']
        require(digest(provision_helper_path) == provision_helper_spec['sha256'] and provision_helper_path.stat().st_size == provision_helper_spec['bytes'], 'Python provisioning helper identity mismatch')
        session_helper_spec = python_runtime.get('session_helper')
        if session_helper_spec is not None:
            session_helper_path = safe_relative(root, 'tools/paramiko_session.py')
            require(digest(session_helper_path) == session_helper_spec['sha256'] and session_helper_path.stat().st_size == session_helper_spec['bytes'], 'Python session helper identity mismatch')
    canonical = json.dumps(files, sort_keys=True, separators=(',', ':')).encode('utf-8')
    source_digest = hashlib.sha256(canonical).hexdigest()
    context = cargo_context(root)
    identity = json.loads(args.build_identity.read_text(encoding='utf-8'))
    require(identity.get('source_sha256') == source_digest, 'Build identity source mismatch')
    require(identity.get('target') == 'x86_64-pc-windows-gnu', 'Build identity target mismatch')
    require(identity.get('metadata_sha256') == digest(args.metadata), 'Build identity metadata mismatch')
    require(identity.get('toolchain') == context['toolchain'] == '1.99.1', 'Build identity toolchain mismatch')
    require(identity.get('package_version') == context['package_version'] == version, 'Build identity package version mismatch')
    require(files['Cargo.lock']['sha256'] == context['cargo_lock_sha256'], 'Cargo.lock context mismatch')
    require(files['Cargo.toml']['sha256'] == context['cargo_toml_sha256'], 'Cargo.toml context mismatch')
    require(files['rust-toolchain.toml']['sha256'] == context['rust_toolchain_sha256'], 'rust-toolchain context mismatch')
    require(identity.get('profile') == args.profile, 'Build identity profile mismatch')
    expected_executables = PACKAGED_EXECUTABLES
    identity_executables = identity.get('executables') or {}
    require(set(identity_executables) == set(expected_executables), 'Build identity executable set mismatch')
    for binary in expected_executables:
        binary_path = args.binary_dir / binary
        require(binary_path.is_file() and not binary_path.is_symlink() and binary_path.read_bytes()[:2] == b'MZ', 'Release PE missing: ' + binary)
        spec = identity_executables[binary]
        require(spec.get('sha256') == digest(binary_path) and spec.get('bytes') == binary_path.stat().st_size, f'Executable identity drift: {binary}')
    name = (f'ar-{version}-{args.profile}-{source_digest[:16]}' if args.short_name
            else f'agentranch-{version}-windows-x86_64-' + args.profile + '-' + source_digest[:16])
    output = output_parent / name
    archive = output_parent / (name + '.zip')
    existing_names = {path.name for path in output_parent.iterdir()} if output_parent.is_dir() else set()
    require(name not in existing_names and (name + '.zip') not in existing_names, 'Package destination already exists; retain prior evidence')
    metadata = json.loads(args.metadata.read_text(encoding='utf-8'))
    require(metadata['workspace_root'].replace('\\', '/').lower() == str(root).replace('\\', '/').lower(), 'Metadata source root mismatch')
    resolved_ids = {node['id'] for node in metadata['resolve']['nodes']}
    package_ids = {package['id'] for package in metadata['packages']}
    missing_package_ids = sorted(resolved_ids - package_ids)
    require(not missing_package_ids, 'Cargo metadata resolved node missing package record: ' + ','.join(missing_package_ids))
    packages = [package for package in metadata['packages'] if package['id'] in resolved_ids]
    locked = tomllib.loads((root / 'Cargo.lock').read_text(encoding='utf-8')).get('package', [])
    locked_ids = {(package['name'], package['version'], package.get('source')) for package in locked}
    for package in packages:
        key = (package['name'], package['version'], package.get('source'))
        require(key in locked_ids, 'Cargo metadata package mismatch: ' + package['id'])
    require(all(package.get('license') or package.get('license_file') for package in packages), 'Dependency license metadata absent')
    for binary in PACKAGED_EXECUTABLES:
        path = args.binary_dir / binary
        require(path.is_file() and path.read_bytes()[:2] == b'MZ', 'Release PE missing: ' + binary)
    output.mkdir(parents=True, exist_ok=False)
    record = {'status': 'PACKAGING', 'created_utc': datetime.datetime.now(datetime.timezone.utc).isoformat(),
        'source_sha256': source_digest, 'source_inventory_sha256': digest(args.inventory),
        'cargo_lock_sha256': context['cargo_lock_sha256'], 'metadata_sha256': digest(args.metadata),
        'cargo_toml_sha256': context['cargo_toml_sha256'], 'rust_toolchain_sha256': context['rust_toolchain_sha256'],
        'build_identity_sha256': digest(args.build_identity),
        'target': 'x86_64-pc-windows-gnu', 'toolchain': context['toolchain'], 'package_version': context['package_version'], 'profile': args.profile,
        'signing': 'UNSIGNED', 'native_runtime_verification': 'NOT_RUN', 'linux_native_verification': 'NOT_RUN_BY_PACKAGER',
        'live_ao_reason_model_verification': 'NOT_AUTHORIZED_NOT_RUN', 'executables': {
            binary: {'sha256': digest(args.binary_dir / binary), 'bytes': (args.binary_dir / binary).stat().st_size}
            for binary in PACKAGED_EXECUTABLES},
        'imports': {}, 'runtime_dlls': [], 'dependencies': [], 'python_runtime': python_runtime,
        'provisioning': provisioning}
    try:
        for binary in PACKAGED_EXECUTABLES:
            shutil.copyfile(args.binary_dir / binary, output / binary)
        queue = [output / binary for binary in PACKAGED_EXECUTABLES]
        inspected = set()
        while queue:
            binary = queue.pop(0)
            if binary.name.lower() in inspected:
                continue
            inspected.add(binary.name.lower())
            try:
                result = subprocess.run([str(args.objdump), '-p', str(binary)], capture_output=True, timeout=30)
            except subprocess.TimeoutExpired as error:
                raise RuntimeError('PE import inspection timed out: ' + binary.name) from error
            require(result.returncode == 0, 'PE import inspection failed: ' + binary.name)
            imports = sorted(set(re.findall(r'DLL Name:\s+([^\s]+)', result.stdout.decode('utf-8', errors='replace'))), key=str.lower)
            require(imports, 'No PE imports observed: ' + binary.name)
            rows = []
            for dll in imports:
                require(Path(dll).name == dll and '/' not in dll and '\\' not in dll, 'Unexpected PE import path')
                lowered = dll.lower()
                if lowered.startswith(('api-ms-win-', 'ext-ms-win-')):
                    rows.append({'name': dll, 'classification': 'windows-api-set'})
                elif (args.system_dir / dll).is_file():
                    rows.append({'name': dll, 'classification': 'windows-system'})
                else:
                    runtime_dll = args.runtime_dir / dll
                    if runtime_dll.is_symlink() or not runtime_dll.resolve().is_relative_to(args.runtime_dir.resolve()):
                        raise RuntimeError('Runtime DLL is outside approved runtime directory: ' + dll)
                    if runtime_dll.is_file():
                        destination = output / dll
                        if not destination.exists():
                            shutil.copyfile(runtime_dll, destination)
                            queue.append(destination)
                            record['runtime_dlls'].append({'name': dll, 'source': str(runtime_dll), 'sha256': digest(destination)})
                        rows.append({'name': dll, 'classification': 'bundled-toolchain-runtime'})
                    else:
                        raise RuntimeError('Unresolved PE dependency: ' + dll)
            record['imports'][binary.name] = rows
        for package in sorted(packages, key=lambda item: item['id']):
            if not package.get('source'):
                continue
            manifest = Path(package['manifest_path'])
            crate = manifest.parent
            package_key = hashlib.sha256(package['id'].encode('utf-8')).hexdigest()[:12]
            license_root = output / 'third-party-licenses' / package_key
            license_paths = set()
            for path in crate.rglob('*'):
                if path.is_file() and not path.is_symlink() and (
                    path.name.lower().startswith(('license', 'licence', 'copying', 'notice', 'authors'))
                    or path.suffix.lower() in ('.license', '.txt')
                ):
                    license_paths.add(path)
            if package.get('license_file'):
                explicit = Path(package['license_file'])
                if not explicit.is_absolute():
                    explicit = crate / explicit
                require(explicit.is_file() and explicit.resolve().is_relative_to(crate.resolve()), 'Dependency license_file missing or escaped crate')
                license_paths.add(explicit)
            entry = {'name': package['name'], 'version': package['version'], 'license': package.get('license'), 'source': package['source'], 'license_files': []}
            for path in sorted(license_paths):
                relative = path.relative_to(crate)
                destination = license_root / relative
                destination.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(path, destination)
                entry['license_files'].append({'file': destination.relative_to(output).as_posix(), 'sha256': digest(destination)})
            entry['license_text_status'] = 'INCLUDED' if entry['license_files'] else 'CRATE_LICENSE_METADATA_ONLY_REVIEW_REQUIRED'
            record['dependencies'].append(entry)
        # Preserve the installed toolchain's runtime licensing texts when a runtime DLL is bundled.
        if record['runtime_dlls']:
            share = args.runtime_dir.parent / 'share/licenses'
            for directory in ('gcc-libs', 'gcc', 'winpthreads', 'libwinpthread', 'mingw-w64', 'mingw-w64-crt', 'mingw-w64-headers', 'msys2-runtime'):
                folder = share / directory
                if folder.is_dir():
                    for path in folder.rglob('*'):
                        if path.is_file() and not path.is_symlink():
                            destination = output / 'third-party-licenses/toolchain' / directory / path.relative_to(folder)
                            destination.parent.mkdir(parents=True, exist_ok=True)
                            shutil.copyfile(path, destination)
        if helper_in_inventory:
            helper_destination = output / 'tools' / 'paramiko_gateway.py'
            helper_destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(safe_relative(root, 'tools/paramiko_gateway.py'), helper_destination)
            provision_helper_destination = output / 'tools' / 'paramiko_provision.py'
            shutil.copyfile(safe_relative(root, 'tools/paramiko_provision.py'), provision_helper_destination)
            if 'tools/paramiko_session.py' in files:
                session_helper_destination = output / 'tools' / 'paramiko_session.py'
                shutil.copyfile(safe_relative(root, 'tools/paramiko_session.py'), session_helper_destination)
        if python_runtime is not None:
            require(digest(provision_helper_destination) == python_runtime['provision_helper']['sha256'], 'Packaged Python provisioning helper identity drift')
            for relative, spec in python_runtime['files'].items():
                source_path = runtime_file(args.python_runtime_dir, relative)
                destination = output / 'runtime' / 'python' / relative
                destination.parent.mkdir(parents=True, exist_ok=True)
                copy_or_link(source_path, destination)
                require(digest(destination) == spec['sha256'] and destination.stat().st_size == spec['bytes'], 'Packaged Python runtime identity drift: ' + relative)
        if provisioning is not None:
            for relative, spec in provisioning['files'].items():
                destination = output / spec['package_path']
                destination.parent.mkdir(parents=True, exist_ok=True)
                require(not destination.exists(), 'Provisioning destination already exists: ' + relative)
                copy_or_link(spec['source'], destination)
                require(digest(destination) == spec['sha256'] and destination.stat().st_size == spec['bytes'],
                        'Packaged provisioning identity drift: ' + relative)
        shutil.copyfile(args.inventory, output / 'SOURCE-INVENTORY.json')
        if python_runtime is not None:
            shutil.copyfile(args.python_runtime_inventory, output / 'PYTHON-RUNTIME-INVENTORY.json')
        shutil.copyfile(args.metadata, output / 'CARGO-METADATA.json')
        require(digest(output / 'CARGO-METADATA.json') == identity['metadata_sha256'] == record['metadata_sha256'], 'Packaged metadata identity drift')
        shutil.copyfile(args.build_identity, output / 'BUILD-IDENTITY.json')
        shutil.copyfile(safe_relative(root, 'README.md'), output / 'README.md')
        for relative in ('Cargo.toml', 'Cargo.lock', 'rust-toolchain.toml', 'packaging/protocol-v1.md', 'README.md'):
            path = safe_relative(root, relative)
            destination = output / 'source-identity' / relative
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(path, destination)
        (output / 'PACKAGE-NOTES.txt').write_text(
            f'agentranch {version} - Windows x86_64 GNU\n'
            'Two entrypoints: double-click agentranch.exe (GUI client); or run\n'
            '  agentranchd.exe --state-dir DIR --real   (isolated backend; writes DIR/api-endpoint.json)\n'
            'For the GUI to discover that daemon, give BOTH the same state dir:\n'
            '  agentranch.exe --real --state-dir DIR      (or pass --api http://127.0.0.1:PORT directly)\n'
            'Without --api and with no api-endpoint.json in its state dir, the GUI runs the engine in-process.\n'
            'Keep aw-cli.exe beside both; aw-cli.exe --api URL|STATE-DIR drives a running daemon from the console.\n'
            'Local experience is a Rust controlled fixture, NOT real AO/Reason/model execution.\n'
            + ('Bundled Python runtime is included at runtime/python/ with hash-bound ABI/version/license inventory; use runtime/python/python.exe for the explicitly configured Paramiko gateway.\n'
               + f"Python runtime version: {python_runtime['python_version']}; Paramiko version: {python_runtime['paramiko_version']}; ABI: {python_runtime['abi']}.\n"
               if python_runtime is not None else
               'The Paramiko gateway helper source is bundled; Python/Paramiko runtime is not bundled and is required only for explicitly configured gateway use.\n')
            + 'External AO/Reason and model access are separate dependencies and are not bundled.\n'
            'This package is unsigned; Windows/SmartScreen may show warnings. No signature claim.\n'
            'This package does not install a service, change PATH, or migrate old state.\n'
            'Closing the GUI is not evidence that a remote worker was cancelled.\n'
            'Linux build/native launch is outside this packaging-only operation and is not verified here.\n'
            'Native package/window verification is tracked separately from package creation.\n'
            'Dependency license metadata and available original texts are included.\n', encoding='utf-8')
        verify_sources(root, files)
        for binary, spec in identity_executables.items():
            require(digest(output / binary) == spec['sha256'] and (output / binary).stat().st_size == spec['bytes'], 'Packaged executable identity drift: ' + binary)
        for relative in ('Cargo.toml', 'Cargo.lock', 'rust-toolchain.toml', 'packaging/protocol-v1.md', 'README.md'):
            require(digest(output / 'source-identity' / relative) == files[relative]['sha256'], 'Packaged source identity drift: ' + relative)
        require(digest(output / 'README.md') == files['README.md']['sha256'], 'Packaged README identity drift')
        record['license_text_gaps'] = [entry['name'] + '-' + entry['version'] for entry in record['dependencies'] if not entry['license_files']]
        record['files'] = {path.relative_to(output).as_posix(): {'bytes': path.stat().st_size, 'sha256': digest(path)} for path in sorted(output.rglob('*')) if path.is_file()}
        record['status'] = 'PACKAGE_CREATED_RUNTIME_NOT_YET_VERIFIED'
        with (output / 'PACKAGE-MANIFEST.json').open('x', encoding='utf-8') as stream:
            json.dump(record, stream, ensure_ascii=False, indent=2)
        zip_level = int(os.environ.get('AGENTRANCH_ZIP_LEVEL', '6'))
        require(0 <= zip_level <= 9, 'invalid AGENTRANCH_ZIP_LEVEL')
        with zipfile.ZipFile(archive, 'x', compression=zipfile.ZIP_DEFLATED,
                             compresslevel=zip_level) as bundle:
            for path in sorted(output.rglob('*')):
                if path.is_file():
                    bundle.write(path, Path(name) / path.relative_to(output))
        print(json.dumps({'status': record['status'], 'source_sha256': source_digest, 'package_dir': str(output), 'zip': str(archive), 'zip_sha256': digest(archive), 'manifest_sha256': digest(output / 'PACKAGE-MANIFEST.json'), 'license_text_gaps': record['license_text_gaps'], 'runtime_dll_count': len(record['runtime_dlls'])}))
    except Exception as error:
        record.update(status='PACKAGE_FAILED_PARTIAL_RETAINED', error=type(error).__name__ + ': ' + str(error))
        with (output / 'PACKAGE-FAILURE.json').open('x', encoding='utf-8') as stream:
            json.dump(record, stream, ensure_ascii=False, indent=2)
        raise


if __name__ == '__main__':
    try:
        main()
    except (OSError, RuntimeError, ValueError, KeyError, json.JSONDecodeError) as error:
        print(f'{type(error).__name__}: {error}', file=sys.stderr)
        raise SystemExit(2)
