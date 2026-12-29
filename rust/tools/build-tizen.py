"""
MonoServer-Tizen6+.wgt — MonoServer 2.0 (Rust) для Samsung Tizen 6+: тот же гибрид,
что MonoServer-Tizen.wgt (страница app/ + .NET-служба, tools/build.py), только служба —
обвязка rust/tizen/ вокруг Rust-сервера:

  python rust/tools/build-tizen.py --so libmonoserver.so --exe MonoServer [--version 2.0.0] [--out dist]

--so  — rust/tools/build.py --tizen-so (armv7 soft-float, glibc 2.17): грузится в
        процесс службы; кладётся в lib/ и res/ — какой каталог даст загрузить, решает ТВ;
--exe — статическая программа armv7 (сборка linux-musl-arm): запасной путь, если
        библиотека не загрузится, — служба запускает её дочерним процессом.
Tizen ниже 6 ни то, ни другое не исполняет — для них MonoServer-Tizen4-5.5.wgt.
Нужен .NET SDK 8+.
"""
import argparse, importlib.util, os, re, shutil, tempfile

RUST = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ROOT = os.path.dirname(RUST)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--so', required=True)
    ap.add_argument('--exe', required=True)
    ap.add_argument('--version')
    ap.add_argument('--out', default=os.path.join(ROOT, 'dist'))
    args = ap.parse_args()
    version = args.version or re.search(r'^version = "([^"]+)"', open(os.path.join(RUST, 'Cargo.toml'), encoding='utf-8').read(), re.M).group(1)
    spec = importlib.util.spec_from_file_location('wgt_build', os.path.join(ROOT, 'tools', 'build.py'))
    wgt = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(wgt)

    def prepare(proj):
        for d in ('lib', 'res'):
            os.makedirs(os.path.join(proj, d), exist_ok=True)
            shutil.copyfile(args.so, os.path.join(proj, d, 'libmonoserver.so'))
        shutil.copyfile(args.exe, os.path.join(proj, 'res', 'monoserver-armv7'))

    os.makedirs(args.out, exist_ok=True)
    work = tempfile.mkdtemp()
    try:
        wgt.build_wgt(version, args.out, work, service=os.path.join(RUST, 'tizen'), prepare=prepare, base='MonoServer-Tizen6+')
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == '__main__':
    main()
