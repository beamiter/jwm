#!/usr/bin/env python3
"""Verify this frontend's frozen host bundle and its immutable public bases."""
import hashlib
import json
import re
from pathlib import Path
try:
 import tomllib
except ModuleNotFoundError:
 import tomli as tomllib


def check_split_core_pin(root, cargo, manifest):
    for field in ('public_core_base', 'adapter_source_core_base', 'frontend_core_revision'):
        assert re.fullmatch(r'[0-9a-f]{40}', manifest[field]), field
    revision = manifest['frontend_core_revision']
    core_url = 'https://github.com/beamiter/jterm_core.git'
    for table in ('dependencies', 'dev-dependencies'):
        for name, dependency in cargo.get(table, {}).items():
            if name.startswith('jterm_'):
                assert dependency.get('git') == core_url and 'path' not in dependency, name
                assert dependency.get('rev') == revision, name
    source = f'git+{core_url}?rev={revision}#{revision}'
    locked = tomllib.loads((root/'Cargo.lock').read_text())
    core_packages = [item for item in locked['package'] if item['name'].startswith('jterm_')]
    expected = {'jterm_core', 'jterm_engine', 'jterm_protocol', 'jterm_remote_client', 'jterm_runtime'}
    assert {item['name'] for item in core_packages} == expected
    assert len(core_packages) == len(expected)
    assert all(item.get('source') == source for item in core_packages)

    packaging = root/'packaging'
    origin = json.loads((packaging/'jterm-core-origin.json').read_text())
    assert (packaging/'jterm-core-revision').read_text().strip() == origin['published_core_commit'] == revision
    archive = packaging/'jterm-core-src.tar.gz'
    checksum = hashlib.sha256(archive.read_bytes()).hexdigest()
    assert checksum == origin['archive_sha256']
    assert (packaging/'jterm-core-src.tar.gz.sha256').read_text().strip() == f'{checksum}  {archive.name}'


root=Path(__file__).resolve().parents[1]
p=root/'vendor/host-adapter-bundle.json'
manifest=json.loads(p.read_text())
assert manifest['schema']==1
remote='https://github.com/beamiter/jcompanion.git'
allowed={'tools/check-host-bundle.py'}
cargo_manifest=manifest.get('cargo_manifest','Cargo.toml')
assert cargo_manifest in ('Cargo.toml','src-tauri/Cargo.toml')
cargo_path=root/cargo_manifest
cargo=tomllib.loads(cargo_path.read_text())
source_dir=str(Path(cargo_manifest).parent/'src')
desktop=cargo['package']['name']=='jwm'
assert manifest['bundle']==('desktop-native-loss-v1' if desktop else 'withdrawal-resume-v1')
if not desktop:
 allowed.add(source_dir+'/eva_task_attention.rs')
if cargo['package']['name'] in ['ember','frost']:
 allowed.add('src/eva_native_trace.rs')
if cargo['package']['name'] in ['forge','anvil']:
 allowed.update({'src/gtk_close.rs', 'src/gtk_presentation.rs', 'src/gtk_clock_fixture.rs',
                 'src/gtk_latency_trace.rs', 'src/gtk_work_wake.rs', 'src/gtk_work_controls.rs',
                 'src/gtk_work_dock.rs'})
packages=['companion-protocol','companion-client'] if desktop else ['companion-host','companion-protocol','companion-client']
for name in packages:
 for item in (root/'vendor'/name).rglob('*'):
  if item.is_file() and not any(part in ['target','__pycache__'] for part in item.relative_to(root).parts):
   allowed.add(str(item.relative_to(root)))
assert allowed==set(manifest['files_sha256']),('unexpected bundle files',allowed^set(manifest['files_sha256']))
for name,want in manifest['files_sha256'].items():
 path=root/name
 assert not Path(name).is_absolute() and '..' not in Path(name).parts and not path.is_symlink()
 assert path.is_file() and hashlib.sha256(path.read_bytes()).hexdigest()==want,name
dependencies=cargo['dependencies'] if cargo_manifest=='Cargo.toml' else cargo['target']['cfg(target_os = "linux")']['dependencies']
prefix='' if cargo_manifest=='Cargo.toml' else '../'
if desktop:
 for name in packages:
  assert dependencies[name]=={'git':remote,'rev':manifest['public_companion_base']}
else:
 assert dependencies['companion-host']=={'version':'0.1.0','path':prefix+'vendor/companion-host'}
patch=cargo['patch'][remote]
assert patch=={name:{'path':prefix+'vendor/'+name} for name in ['companion-protocol','companion-client']}
split_provenance='frontend_core_revision' in manifest or 'adapter_source_core_base' in manifest
if split_provenance:
 assert not desktop
 check_split_core_pin(root,cargo,manifest)
else:
 for table in ['dependencies','dev-dependencies']:
  core=cargo.get(table,{}).get('jterm_core')
  if core:
   assert core.get('git','').removesuffix('.git')=='https://github.com/beamiter/jterm_core'
   assert core.get('rev')==manifest['public_core_base'] and 'path' not in core
for package in packages:
 data=tomllib.loads((root/'vendor'/package/'Cargo.toml').read_text())
 assert data['package']['name']==package and data['package']['version']==manifest['version']
 for name,dependency in data['dependencies'].items():
  if name in ['companion-protocol','companion-client','companion-core','eva-character-atlas']:
   assert dependency.get('git')==remote and dependency.get('rev')==manifest['public_companion_base'] and 'path' not in dependency
result={'passed':True,'files':len(allowed),'bundle':manifest['bundle'],'public_companion_base':manifest['public_companion_base'],'public_core_base':manifest.get('public_core_base'),'bundle_manifest_sha256':hashlib.sha256(p.read_bytes()).hexdigest()}
if split_provenance:
 result['frontend_core_revision']=manifest['frontend_core_revision']
print(json.dumps(result))
