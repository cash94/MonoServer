"""
Сборка MonoServer-Tizen2.4-3.wgt: python build.py

Зависимости движка ставит npm по service/package-lock.json (без скриптов
установки). WebSocket-трекеры вырезаны: им нужен WebRTC, которого в Node нет.
Подписи внутри нет: пакет подписывает тот, кто ставит.
--out-service КАТАЛОГ — только разложить службу, для проверки обычным Node.
"""
import os, shutil, subprocess, sys, zipfile
import xml.etree.ElementTree as ET

ROOT = os.path.dirname(os.path.abspath(__file__))
SERVICE = os.path.join(ROOT, 'service')
BUILD = os.path.join(ROOT, 'build')
OUT = os.path.join(os.path.dirname(ROOT), 'dist', 'MonoServer-Tizen2.4-3.wgt')
# только для WebSocket-трекеров
DROP = {'simple-peer', 'simple-websocket', 'get-browser-rtc', 'ws', 'ultron', 'options', '.bin', '.package-lock.json'}
SKIP_DIRS = {'test', 'tests', 'example', 'examples', 'bench', 'benchmark', 'perf', 'dist', '.github'}
KEEP = ('.js', '.json')


def prepare(target):
    if not os.path.isdir(os.path.join(SERVICE, 'node_modules')):
        subprocess.check_call('npm ci --ignore-scripts --no-audit --no-fund', cwd=SERVICE, shell=True)
    shutil.rmtree(target, ignore_errors=True)
    os.makedirs(target)
    for name in os.listdir(SERVICE):
        if name.endswith('.js') or name in ('page.html', 'package.json', 'roots.json', 'THIRD-PARTY.txt'):
            shutil.copy(os.path.join(SERVICE, name), target)
    modules = os.path.join(SERVICE, 'node_modules')
    for folder, dirs, files in os.walk(modules):
        rel = os.path.relpath(folder, modules)
        top = rel.split(os.sep)[0]
        if top in DROP:
            dirs[:] = []
            continue
        dirs[:] = [d for d in dirs if d not in SKIP_DIRS and d not in DROP]
        for name in files:
            if name in DROP or not (name.endswith(KEEP) or name.upper().startswith('LICEN')) or name.endswith('.min.js'):
                continue
            to = os.path.join(target, 'node_modules', rel)
            os.makedirs(to, exist_ok=True)
            shutil.copy(os.path.join(folder, name), to)
    stub = os.path.join(target, 'node_modules', 'bittorrent-tracker', 'lib', 'client', 'websocket-tracker.js')
    with open(stub, 'w', encoding='utf-8', newline='\n') as f:
        f.write('module.exports = null\n')


def pack():
    prepare(os.path.join(BUILD, 'service'))
    files = {}
    for base, prefix in ((os.path.join(ROOT, 'app'), ''), (os.path.join(BUILD, 'service'), 'service/')):
        for folder, _, names in os.walk(base):
            for name in names:
                path = os.path.join(folder, name)
                files[prefix + os.path.relpath(path, base).replace(os.sep, '/')] = path
    ET.parse(files['config.xml'])
    os.makedirs(os.path.dirname(OUT), exist_ok=True)
    with zipfile.ZipFile(OUT, 'w', zipfile.ZIP_DEFLATED) as z:
        for name in sorted(files):
            info = zipfile.ZipInfo(name)
            info.compress_type = zipfile.ZIP_DEFLATED
            info.create_system = 3
            info.external_attr = 0o100644 << 16
            with open(files[name], 'rb') as f:
                z.writestr(info, f.read())
    shutil.rmtree(BUILD, ignore_errors=True)
    print(OUT, len(files), os.path.getsize(OUT))


if len(sys.argv) == 3 and sys.argv[1] == '--out-service':
    prepare(sys.argv[2])
else:
    pack()
