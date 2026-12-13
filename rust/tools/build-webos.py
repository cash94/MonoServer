"""
MonoServer-webOS.ipk — MonoServer 2.x (Rust) для телевизоров LG на webOS:

  python3 rust/tools/build-webos.py --exe MonoServer [--version 2.0.6] [--out dist]

--exe — статическая программа armv7 (сборка linux-musl-arm, rust/tools/build.py --linux):
        пользовательское пространство webOS 32-битное на всех моделях.

В пакете: страница app/index.html — та же, что в MonoServer-Tizen.wgt, — и служба
webos/service (service.js, monoserver.sh), которая запускает сервер. Корни TLS
(cacert.pem) — из системы, где идёт сборка. Нужен Node.js: пакует ares-package.
"""
import argparse, json, os, re, shutil, subprocess, tempfile

RUST = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ROOT = os.path.dirname(RUST)
CLI = '@webos-tools/cli@3.2.6'
CERTS = ('/etc/ssl/certs/ca-certificates.crt', '/etc/pki/tls/certs/ca-bundle.crt', '/etc/ssl/cert.pem')


def set_version(path, version):
    data = json.load(open(path, encoding='utf-8'))
    data['version'] = version
    with open(path, 'w', encoding='utf-8') as f:
        json.dump(data, f, ensure_ascii=False, indent=4)
    return data


def check_exe(path):
    """armv7, статическая: другая на телевизоре не запустится, а узнали бы об этом только там"""
    with open(path, 'rb') as f:
        head = f.read(4096)
    if head[:5] != b'\x7fELF\x01' or head[18:20] != b'\x28\x00':
        raise SystemExit('%s — не 32-битная программа ARM' % path)
    if b'/lib/ld-' in head:
        raise SystemExit('%s — не статическая: нужна сборка linux-musl-arm' % path)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--exe', required=True)
    ap.add_argument('--version')
    ap.add_argument('--out', default=os.path.join(ROOT, 'dist'))
    args = ap.parse_args()
    version = args.version or re.search(r'^version = "([^"]+)"', open(os.path.join(RUST, 'Cargo.toml'), encoding='utf-8').read(), re.M).group(1)
    check_exe(args.exe)
    certs = next((p for p in CERTS if os.path.isfile(p)), None)
    if not certs:
        raise SystemExit('не нашёл корневых сертификатов: ' + ', '.join(CERTS))

    work = tempfile.mkdtemp()
    try:
        app, svc = os.path.join(work, 'app'), os.path.join(work, 'service')
        shutil.copytree(os.path.join(ROOT, 'webos', 'app'), app)
        shutil.copytree(os.path.join(ROOT, 'webos', 'service'), svc)
        page = open(os.path.join(ROOT, 'app', 'index.html'), encoding='utf-8').read()
        # webapis.js есть только на Tizen
        page, n = re.subn(r'<script src="\$WEBAPIS/[^"]*"></script>\n', '', page)
        if n != 1:
            raise SystemExit('app/index.html: не нашёл подключение webapis.js')
        open(os.path.join(app, 'index.html'), 'w', encoding='utf-8', newline='\n').write(page)
        info = set_version(os.path.join(app, 'appinfo.json'), version)
        set_version(os.path.join(svc, 'package.json'), version)
        shutil.copyfile(args.exe, os.path.join(svc, 'MonoServer'))
        shutil.copyfile(certs, os.path.join(svc, 'cacert.pem'))
        shutil.copyfile(os.path.join(RUST, 'THIRD-PARTY-NOTICES.txt'), os.path.join(svc, 'THIRD-PARTY-NOTICES.txt'))
        for f in ('MonoServer', 'monoserver.sh'):
            os.chmod(os.path.join(svc, f), 0o755)
        os.makedirs(args.out, exist_ok=True)
        subprocess.check_call(['npx', '-y', '-p', CLI, 'ares-package', '--no-minify', app, svc, '-o', args.out])
        name = '%s_%s_all.ipk' % (info['id'], version)
        shutil.copyfile(os.path.join(args.out, name), os.path.join(args.out, 'MonoServer-webOS.ipk'))
        print('==', name, '-> MonoServer-webOS.ipk', flush=True)
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == '__main__':
    main()
