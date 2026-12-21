"""
MonoServer-Synology.spk — пакет Центра пакетов Synology DSM 7.0+ (ручная установка).

  python3 rust/tools/build-synology.py [--version 2.0.13] [--build 1] [--dist dist]

Берёт статические сборки musl из --dist (MonoServer-linux-musl-{x64,arm64,arm}.tar.gz —
их делает rust/tools/build.py --linux): все три едут в одном пакете arch="noarch", нужную
выбирает synology/scripts/start-stop-status по uname -m. Набор Synology (pkgscripts-ng)
не нужен: .spk — обычный tar.

Устройство .spk (Synology Package Developer Guide, DSM 7):
  INFO                  — synology/INFO.in: версия x.y.z-NNNN, os_min_ver 7.0, checksum
  package.tgz           — то, что ляжет в /var/packages/monoserver/target:
                          bin/MonoServer-{x64,arm64,arm}, THIRD-PARTY-NOTICES.txt
  scripts/              — start-stop-status и пустые pre/post-скрипты
  conf/privilege        — run-as package: DSM 7 не даёт сторонним пакетам root
  PACKAGE_ICON.PNG      — 64×64, PACKAGE_ICON_256.PNG — 256×256 (из app/icon.png)
Данные — /var/packages/monoserver/var (SYNOPKG_PKGVAR), порт 8099.
"""
import argparse, hashlib, io, os, re, tarfile, time

RUST = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ROOT = os.path.dirname(RUST)
SRC = os.path.join(ROOT, 'synology')
ARCHES = ('x64', 'arm64', 'arm')


def unix_text(path):
    return open(path, 'rb').read().replace(b'\r\n', b'\n')


def icon(size):
    from PIL import Image
    im = Image.open(os.path.join(ROOT, 'app', 'icon.png')).convert('RGBA')
    side = max(im.size)
    sq = Image.new('RGBA', (side, side), (0, 0, 0, 0))
    sq.paste(im, ((side - im.size[0]) // 2, (side - im.size[1]) // 2))
    buf = io.BytesIO()
    sq.resize((size, size), Image.LANCZOS).save(buf, 'PNG')
    return buf.getvalue()


def add(tar, name, data, mode, mtime):
    ti = tarfile.TarInfo(name)
    ti.size = len(data)
    ti.mode = mode
    ti.uid = ti.gid = 0
    ti.uname = ti.gname = 'root'
    ti.mtime = mtime
    tar.addfile(ti, io.BytesIO(data))


def add_dir(tar, name, mtime):
    ti = tarfile.TarInfo(name)
    ti.type = tarfile.DIRTYPE
    ti.mode = 0o755
    ti.uname = ti.gname = 'root'
    ti.mtime = mtime
    tar.addfile(ti)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--version', help='версия MonoServer x.y.z (по умолчанию из rust/Cargo.toml)')
    ap.add_argument('--build', type=int, default=1, help='номер сборки пакета: 2.0.13-0001, -0002…')
    ap.add_argument('--dist', default=os.path.join(ROOT, 'dist'), help='где архивы musl и куда класть .spk')
    args = ap.parse_args()
    version = args.version or re.search(
        r'^version = "([^"]+)"', open(os.path.join(RUST, 'Cargo.toml'), encoding='utf-8').read(), re.M).group(1)
    if not re.match(r'^\d+\.\d+\.\d+$', version):
        raise SystemExit('версия должна быть вида 2.0.13: ' + version)
    spk_version = '%s-%04d' % (version, args.build)
    mtime = int(time.time())

    # package.tgz
    pkg = io.BytesIO()
    notices = None
    with tarfile.open(fileobj=pkg, mode='w:gz', format=tarfile.GNU_FORMAT) as tar:
        add_dir(tar, 'bin', mtime)
        for arch in ARCHES:
            src = os.path.join(args.dist, 'MonoServer-linux-musl-%s.tar.gz' % arch)
            if not os.path.exists(src):
                raise SystemExit('нет %s (rust/tools/build.py --linux)' % src)
            with tarfile.open(src) as t:
                names = t.getnames()
                if 'MonoServer' not in names:
                    raise SystemExit('%s: нет программы MonoServer' % src)
                add(tar, 'bin/MonoServer-' + arch, t.extractfile('MonoServer').read(), 0o755, mtime)
                if notices is None and 'THIRD-PARTY-NOTICES.txt' in names:
                    notices = t.extractfile('THIRD-PARTY-NOTICES.txt').read()
        if notices:
            add(tar, 'THIRD-PARTY-NOTICES.txt', notices, 0o644, mtime)
    pkg = pkg.getvalue()

    info = unix_text(os.path.join(SRC, 'INFO.in')).decode('utf-8').replace('@VERSION@', spk_version)
    if not info.endswith('\n'):
        info += '\n'
    info += 'checksum="%s"\n' % hashlib.md5(pkg).hexdigest()
    for key in ('package', 'version', 'os_min_ver', 'arch', 'displayname', 'description', 'maintainer'):
        if not re.search(r'^%s="[^"]+"$' % key, info, re.M):
            raise SystemExit('INFO: нет ' + key)

    os.makedirs(args.dist, exist_ok=True)
    target = os.path.join(args.dist, 'MonoServer-Synology_%s.spk' % spk_version)
    with tarfile.open(target, 'w', format=tarfile.USTAR_FORMAT) as spk:
        add(spk, 'INFO', info.encode('utf-8'), 0o644, mtime)
        add(spk, 'package.tgz', pkg, 0o644, mtime)
        add_dir(spk, 'scripts', mtime)
        for name in sorted(os.listdir(os.path.join(SRC, 'scripts'))):
            add(spk, 'scripts/' + name, unix_text(os.path.join(SRC, 'scripts', name)), 0o755, mtime)
        add_dir(spk, 'conf', mtime)
        add(spk, 'conf/privilege', unix_text(os.path.join(SRC, 'conf', 'privilege')), 0o644, mtime)
        add(spk, 'PACKAGE_ICON.PNG', icon(64), 0o644, mtime)
        add(spk, 'PACKAGE_ICON_256.PNG', icon(256), 0o644, mtime)
    fixed = os.path.join(args.dist, 'MonoServer-Synology.spk')
    with open(target, 'rb') as a, open(fixed, 'wb') as b:
        b.write(a.read())
    print('==', target)


if __name__ == '__main__':
    main()
