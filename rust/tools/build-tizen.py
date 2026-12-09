"""
MonoServer-Tizen.tpk — MonoServer 2.0 для Samsung Tizen (rust/tizen/):

  python rust/tools/build-tizen.py --so путь/libmonoserver.so [--version 2.0.0] [--out dist]

libmonoserver.so — из rust/tools/build.py --tizen-so (armv7 soft-float). Кладётся
в пакет дважды, в lib/ и res/: какой каталог пакета прошивка даст загрузить —
выясняется на ТВ (служба пробует оба). Подписей в пакете нет: подписывает тот,
кто ставит (Apps2Samsung, Tizen Studio), своим сертификатом Samsung. Нужен .NET
SDK 8+ (Tizen.NET.Sdk dotnet скачает сам).
"""
import argparse, os, re, shutil, subprocess, tempfile, zipfile

RUST = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ROOT = os.path.dirname(RUST)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--so', required=True)
    ap.add_argument('--version')
    ap.add_argument('--out', default=os.path.join(ROOT, 'dist'))
    args = ap.parse_args()
    version = args.version or re.search(r'^version = "([^"]+)"', open(os.path.join(RUST, 'Cargo.toml'), encoding='utf-8').read(), re.M).group(1)
    work = tempfile.mkdtemp()
    try:
        proj = os.path.join(work, 'tizen')
        shutil.copytree(os.path.join(RUST, 'tizen'), proj, ignore=shutil.ignore_patterns('bin', 'obj', 'lib'))
        for d in ('lib', 'res'):
            os.makedirs(os.path.join(proj, d), exist_ok=True)
            shutil.copyfile(args.so, os.path.join(proj, d, 'libmonoserver.so'))
        man = os.path.join(proj, 'tizen-manifest.xml')
        text = open(man, encoding='utf-8').read()
        text = re.sub(r'(<manifest\b[^>]*\bversion=")[^"]*(")', r'\g<1>' + version + r'\g<2>', text, count=1)
        open(man, 'w', encoding='utf-8').write(text)
        subprocess.check_call(['dotnet', 'build', '-c', 'Release', '-nologo', '-v', 'q'], cwd=proj)
        tpk = None
        for folder, _, files in os.walk(os.path.join(proj, 'bin')):
            for f in files:
                if f.endswith('.tpk'):
                    tpk = os.path.join(folder, f)
        if not tpk:
            raise SystemExit('tpk не собрался')
        os.makedirs(args.out, exist_ok=True)
        dest = os.path.join(args.out, 'MonoServer-Tizen_%s.tpk' % version)
        with zipfile.ZipFile(tpk) as src, zipfile.ZipFile(dest, 'w', zipfile.ZIP_DEFLATED) as z:
            for info in src.infolist():
                n = info.filename
                # Подписи Tizen.NET.Sdk (сертификат разработчика Tizen) — не для ТВ Samsung
                if n == 'author-signature.xml' or re.match(r'signature\d+\.xml$', n):
                    continue
                z.writestr(info, src.read(n))
        shutil.copyfile(dest, os.path.join(args.out, 'MonoServer-Tizen.tpk'))
        print('==', dest)
        with zipfile.ZipFile(dest) as z:
            for n in z.namelist():
                print('  ', n)
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == '__main__':
    main()
