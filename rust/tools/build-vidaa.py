"""
MonoServer-VIDAA.ipk — MonoServer 2.0 (Rust) для Hisense VIDAA 9.5+ из VidaApp Store:
пакет Format 3 с Runtime Native, плитка запускает start_monoserver.sh (rust/vidaa/),
тот поднимает сервер в фоне на порту 8099 и заменяется экраном monoserver-ui
(rust/vidaa/ui, StartCfg.ProcessName) — он регистрируется в менеджере приложений ТВ.
Схема как у работающих приложений магазина (Zapret TV, TorrServe VIDAA).

  python rust/tools/build-vidaa.py --exe MonoServer --ui monoserver-ui [--version 2.0.9] [--out dist]

Версия пакета VIDAA идёт впереди серверной: в магазине уже были 2.0.6/2.0.7 при сервере 2.0.3/2.0.4,
а магазин принимает только строго большую версию. Поэтому по умолчанию берётся версия сервера
из Cargo.toml с последней цифрой + VIDAA_AHEAD (сервер 2.0.6 → пакет 2.0.9). Выпуск только экрана
без нового сервера — явный --version выше текущей в магазине (vidaapp-store.cjs apps).

--exe — сервер linux-arm (armv7-unknown-linux-gnueabihf.2.17, rust/tools/build.py),
--ui  — экран (cd rust/vidaa/ui && cargo zigbuild --release --target armv7-unknown-linux-gnueabihf.2.17):
        у VIDAA userspace armhf, glibc 2.31, /lib/ld-linux-armhf.so.3.
Правила магазина (catalog-ipk.cjs из комплекта автора): файлы только в
APPS/pkgs/<пакет>/ и APPS/pkgs/appconfigs/<AppId>_config.json (побайтно = appconfig.json),
без скриптов установки и ссылок, без записи группе/всем, Architecture mtk9618/mtk9655,
без корневой записи «./» в tar, до 32 МБ.
"""
import argparse, gzip, io, json, os, re, struct, tarfile, time
from PIL import Image

RUST = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ROOT = os.path.dirname(RUST)
VIDAA = os.path.join(RUST, 'vidaa')

PKG = 'tv.j0hnny94.monoserver'
APPID = '99010301'   # диапазон автора j0hnny94: 99010300–99010399 (00 — TorrStream)
NAME = 'MonoServer'
MAIN = 'start_monoserver.sh'
UI = 'monoserver-ui'
VIDAA_AHEAD = 3   # на сколько последняя цифра версии VIDAA впереди серверной
KEYSET = ['0xf000', '0xf001', '0xf002', '0xf003', '0xf00b', '0xf048']


def icon_png(size):
    src = Image.open(os.path.join(ROOT, 'app', 'icon.png')).convert('RGBA')
    src.thumbnail((int(size * 0.8), int(size * 0.8)), Image.LANCZOS)
    img = Image.new('RGBA', (size, size), (0, 0, 0, 0))
    img.paste(src, ((size - src.width) // 2, (size - src.height) // 2), src)
    buf = io.BytesIO()
    img.save(buf, 'PNG')
    return buf.getvalue()


def vidaa_version():
    server = re.search(r'^version = "([^"]+)"', open(os.path.join(RUST, 'Cargo.toml'), encoding='utf-8').read(), re.M).group(1)
    parts = server.split('.')
    parts[-1] = str(int(parts[-1]) + VIDAA_AHEAD)
    return '.'.join(parts)


def tar_gz(entries):
    # entries: (имя, данные или None для каталога, режим)
    raw = io.BytesIO()
    now = int(time.time())
    with tarfile.open(fileobj=raw, mode='w', format=tarfile.USTAR_FORMAT) as tar:
        for name, data, mode in entries:
            ti = tarfile.TarInfo(name)
            ti.mode, ti.mtime, ti.uid, ti.gid, ti.uname, ti.gname = mode, now, 0, 0, 'root', 'root'
            if data is None:
                ti.type = tarfile.DIRTYPE
                tar.addfile(ti)
            else:
                ti.size = len(data)
                tar.addfile(ti, io.BytesIO(data))
    return gzip.compress(raw.getvalue(), mtime=0)


def ar(members):
    out = [b'!<arch>\n']
    for name, data in members:
        out.append(('%-16s%-12s%-6s%-6s%-8s%-10s' % (name, '0', '0', '0', '100644', len(data))).encode() + b'`\n')
        out.append(data + (b'\n' if len(data) % 2 else b''))
    return b''.join(out)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--exe', required=True)
    ap.add_argument('--ui', required=True)
    ap.add_argument('--version')
    ap.add_argument('--arch', default='mtk9618', choices=['mtk9618', 'mtk9655'])
    ap.add_argument('--out', default=os.path.join(ROOT, 'dist'))
    args = ap.parse_args()
    version = args.version or vidaa_version()

    def armhf(path, what):
        b = open(path, 'rb').read()
        # ELF32 ARM, EABI5 hard-float — иначе на ТВ не запустится
        if b[:5] != b'\x7fELF\x01' or struct.unpack('<H', b[18:20])[0] != 40 or not struct.unpack('<I', b[36:40])[0] & 0x400:
            raise SystemExit(what + ': нужна сборка linux-arm (armhf), а не ' + path)
        return b
    exe = armhf(args.exe, '--exe')
    ui = armhf(args.ui, '--ui')

    appconfig = json.dumps({
        'AppId': APPID, 'Main': MAIN, 'Name': NAME, 'Version': version, 'Packaged': True,
        'PackageName': PKG, 'Format': 3, 'ConfigVersion': 3,
        # Окно DirectFB — с правом на графику, как у Zapret TV и TorrServe VIDAA
        'Permissions': {'AccessControl': {'AppLevel': 'system_core', 'Required': ['com.vidaa.permission.GRAPHICS_RENDER']}},
        'Portals': [{'Id': 'main', 'Runtime': 'Native', 'StartCfg': {
            # RegisterName = AppId: под этим именем экран регистрируется в APM (registerApp)
            'IsNetworkRequired': False, 'RegisterName': APPID, 'Type': 'nativeType', 'ProcessName': UI,
            'BackGroundModeSupport': False, 'KeySet': KEYSET}}],
    }, indent=2, ensure_ascii=False).encode() + b'\n'
    appmgr = json.dumps({
        'home': {'title': NAME, 'url': 'pkgapp://%s/apps/%s' % (PKG, MAIN), 'image': 'file:///APPS/pkgs/%s/icon.png' % PKG,
                 'storeType': 99, 'from': 'app-store', 'type': 'nativeType', 'packaged': True},
        'apm': {'enable': True, 'uiname': 'monoserver', 'keyPriority': 9400, 'isKeepAlive': False},
        'install': {'target': 'APPS/pkgs'},
    }, indent=2).encode() + b'\n'
    packageinfo = json.dumps({
        'AppId': APPID, 'AppName': NAME, 'Architecture': args.arch, 'Description': 'MonoServer torrent streaming server (port 8099)',
        'DualChannel': False, 'Format': 1, 'Id': PKG, 'Maintainer': 'TorrStream', 'PackageType': 'Entry',
        'Persistent': True, 'Section': 'native', 'UpgradeMode': 1, 'Userid': '554:554', 'Version': version,
    }, indent=2).encode() + b'\n'
    control = ('Package: %s\nVersion: %s\nArchitecture: %s\nMaintainer: TorrStream\nSection: native\n'
               'Priority: optional\nAppId: %s\nAppName: %s\nFormat: 1\nPackageType: Entry\nPersistent: true\n'
               'DualChannel: false\nUnrenewable: false\nUpgradeMode: 1\nUserid: 554:554\n'
               'Description: MonoServer torrent streaming server for VIDAA (HTTP port 8099)\n') % (PKG, version, args.arch, APPID, NAME)

    def read(name):
        return open(os.path.join(VIDAA, name), 'rb').read()

    own = './APPS/pkgs/' + PKG
    entries = [('./APPS', None, 0o755), ('./APPS/pkgs', None, 0o755), (own, None, 0o755), (own + '/bin', None, 0o755),
               ('./APPS/pkgs/appconfigs', None, 0o755)]
    entries += [
        (own + '/' + MAIN, read(MAIN).replace(b'\r\n', b'\n'), 0o755),
        (own + '/bin/MonoServer', exe, 0o755),
        (own + '/bin/' + UI, ui, 0o755),
        (own + '/cacert.pem', read('cacert.pem'), 0o644),
        (own + '/appconfig.json', appconfig, 0o644),
        (own + '/packageinfo.json', packageinfo, 0o644),
        (own + '/appmgr.json', appmgr, 0o644),
        # DejaVu Sans зашит в monoserver-ui — его лицензия рядом
        (own + '/LICENSE.DejaVu.txt', read('ui/fonts/LICENSE.DejaVu.txt'), 0o644),
        (own + '/icon.png', icon_png(400), 0o644),
        ('./APPS/pkgs/appconfigs/%s_config.json' % APPID, appconfig, 0o644),
    ]
    notices = os.path.join(os.path.dirname(os.path.abspath(args.exe)), 'THIRD-PARTY-NOTICES.txt')
    if os.path.exists(notices):
        entries.append((own + '/THIRD-PARTY-NOTICES.txt', open(notices, 'rb').read(), 0o644))

    ipk = ar([('debian-binary', b'2.0\n'),
              ('control.tar.gz', tar_gz([('./control', control.encode(), 0o644)])),
              ('data.tar.gz', tar_gz(entries))])
    if len(ipk) > 32 * 1024 * 1024:
        raise SystemExit('ipk больше 32 МБ — магазин не примет')
    os.makedirs(args.out, exist_ok=True)
    out = os.path.join(args.out, '%s_%s_%s.ipk' % (PKG, version, args.arch))
    open(out, 'wb').write(ipk)
    print('собрано: %s (%d байт)' % (out, len(ipk)))


if __name__ == '__main__':
    main()
