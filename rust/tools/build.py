"""
Сборки MonoServer 2.0 (Rust) — на Linux x64, кросс-компиляцией:

  python3 rust/tools/build.py [--version 2.0.0] [--out dist] [--linux] [--windows] [--macos] [--tizen-so] [--tizen-so-no-tls] [--android] [--kernels]

--linux    MonoServer-linux-{x64,arm64,arm}.tar.gz (glibc ≥ 2.17) и
           MonoServer-linux-musl-{x64,arm64,arm}.tar.gz (статические — Alpine, OpenWRT):
           MonoServer + monoserver.sh, как у 1.0.x (monoserver.sh и пакеты ASUSTOR — те же)
--windows  MonoServer-windows-x64.zip: MonoServer.exe + monoserver.cmd
--macos    MonoServer-macos.tar.gz: универсальная MonoServer (arm64 + x86_64, macOS 11+) +
           macos/monoserver.sh; только на macOS (cargo + lipo + codesign из Xcode)
--tizen-so rust/target/tizen/libmonoserver.so — armv7 soft-float (armel, как ТВ Samsung),
           glibc ≥ 2.17; пакет из неё собирает tools/build-tizen.py (нужен .NET SDK)
--tizen-so-no-tls rust/target/tizen-notls/libmonoserver.so — отдельная сборка для Tizen 4/5
           без ELF TLS; нужна nightly с rust-src (перекомпиляция std через build-std)
--android  android/app/src/main/jniLibs/<abi>/libmonoserver.so — программа для
           ServerService (arm64-v8a, armeabi-v7a); нужен ANDROID_NDK_HOME
--kernels  service/kernels/monoserver.kernels.wasm — ядра Rust для C#-версии (Tizen ниже 6,
           service/RustKernels.cs) из rust/kernels; цель wasm32v1-none (rustup target add)

Нужны: rustup с целями, zig (pip install ziglang) и cargo-zigbuild — для всего,
кроме Android (там clang из NDK).
"""
import argparse, os, re, runpy, shutil, subprocess, sys, tarfile, zipfile

RUST = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ROOT = os.path.dirname(RUST)
TARGET = os.environ.get('CARGO_TARGET_DIR') or os.path.join(RUST, 'target')

LINUX = [
    ('x86_64-unknown-linux-gnu.2.17', 'linux-x64'),
    ('aarch64-unknown-linux-gnu.2.17', 'linux-arm64'),
    ('armv7-unknown-linux-gnueabihf.2.17', 'linux-arm'),
    ('x86_64-unknown-linux-musl', 'linux-musl-x64'),
    ('aarch64-unknown-linux-musl', 'linux-musl-arm64'),
    ('armv7-unknown-linux-musleabihf', 'linux-musl-arm'),
]
# Windows arm64 (aarch64-pc-windows-gnullvm) zig не линкует: нет libunwind для этой цели
WINDOWS = [
    ('x86_64-pc-windows-gnu', 'windows-x64'),
]
TIZEN = 'armv7-unknown-linux-gnueabi.2.17'
ANDROID = [
    ('aarch64-linux-android', 'arm64-v8a', 'aarch64-linux-android24-clang'),
    ('armv7-linux-androideabi', 'armeabi-v7a', 'armv7a-linux-androideabi24-clang'),
]


def run(cmd, env=None):
    print('$', ' '.join(cmd), flush=True)
    subprocess.check_call(cmd, cwd=RUST, env=env)


def out_dir(target):
    # Суффикс версии glibc (.2.17) — только для zig, каталог сборки без него
    return os.path.join(TARGET, re.sub(r'\.\d+\.\d+$', '', target), 'release')


def zigbuild(target):
    run(['cargo', 'zigbuild', '--release', '--bin', 'MonoServer', '--target', target])


def notices():
    return open(os.path.join(RUST, 'THIRD-PARTY-NOTICES.txt'), 'rb').read()


def build_linux(version, out):
    for target, name in LINUX:
        zigbuild(target)
        exe = os.path.join(out_dir(target), 'MonoServer')
        dest = os.path.join(out, '%s_%s.tar.gz' % ('MonoServer-' + name, version))
        with tarfile.open(dest, 'w:gz') as tar:
            for path, arc, mode in ((exe, 'MonoServer', 0o755), (os.path.join(ROOT, 'linux', 'monoserver.sh'), 'monoserver.sh', 0o755),
                                    (os.path.join(RUST, 'THIRD-PARTY-NOTICES.txt'), 'THIRD-PARTY-NOTICES.txt', 0o644)):
                info = tar.gettarinfo(path, arcname=arc)
                info.mode, info.uid, info.gid, info.uname, info.gname = mode, 0, 0, '', ''
                with open(path, 'rb') as f:
                    tar.addfile(info, f)
        shutil.copyfile(dest, os.path.join(out, 'MonoServer-%s.tar.gz' % name))
        print('==', dest, flush=True)


def build_windows(version, out):
    for target, name in WINDOWS:
        zigbuild(target)
        dest = os.path.join(out, '%s_%s.zip' % ('MonoServer-' + name, version))
        with zipfile.ZipFile(dest, 'w', zipfile.ZIP_DEFLATED) as z:
            z.write(os.path.join(out_dir(target), 'MonoServer.exe'), 'MonoServer.exe')
            z.write(os.path.join(ROOT, 'windows', 'monoserver.cmd'), 'monoserver.cmd')
            z.write(os.path.join(RUST, 'THIRD-PARTY-NOTICES.txt'), 'THIRD-PARTY-NOTICES.txt')
        shutil.copyfile(dest, os.path.join(out, 'MonoServer-%s.zip' % name))
        print('==', dest, flush=True)


MACOS = ('aarch64-apple-darwin', 'x86_64-apple-darwin')


def build_macos(version, out):
    env = dict(os.environ, MACOSX_DEPLOYMENT_TARGET='11.0')
    for target in MACOS:
        run(['cargo', 'build', '--release', '--bin', 'MonoServer', '--target', target], env)
    exe = os.path.join(TARGET, 'macos', 'MonoServer')
    os.makedirs(os.path.dirname(exe), exist_ok=True)
    run(['lipo', '-create', '-output', exe] + [os.path.join(TARGET, t, 'release', 'MonoServer') for t in MACOS])
    # Подписи Apple нет — подпись без сертификата (ad-hoc): без неё arm64 не запустится
    run(['codesign', '--force', '--sign', '-', exe])
    dest = os.path.join(out, 'MonoServer-macos_%s.tar.gz' % version)
    with tarfile.open(dest, 'w:gz') as tar:
        for path, arc, mode in ((exe, 'MonoServer', 0o755), (os.path.join(ROOT, 'macos', 'monoserver.sh'), 'monoserver.sh', 0o755),
                                (os.path.join(RUST, 'THIRD-PARTY-NOTICES.txt'), 'THIRD-PARTY-NOTICES.txt', 0o644)):
            info = tar.gettarinfo(path, arcname=arc)
            info.mode, info.uid, info.gid, info.uname, info.gname = mode, 0, 0, '', ''
            with open(path, 'rb') as f:
                tar.addfile(info, f)
    shutil.copyfile(dest, os.path.join(out, 'MonoServer-macos.tar.gz'))
    print('==', dest, flush=True)


def build_tizen_so(no_native_tls=False):
    cmd = ['cargo', 'zigbuild', '--release', '--lib', '--target', TIZEN]
    env = None
    if no_native_tls:
        # std::thread_local использует pthread keys; LLVM и C-компилятор
        # эмулируют любые оставшиеся явно объявленные thread-local переменные.
        cmd += ['-Z', 'build-std=std,panic_unwind', '--features', 'tizen-webpki-roots']
        env = os.environ.copy()
        # Режим релизной линковки Zig также нужен: в debug runtime Zig
        # сам создаёт нативный TLS для обработчика аварий.
        flags = ['-Zhas-thread-local=no', '-Ztls-model=emulated',
                 '-C', 'link-arg=-O2', '-C', 'link-arg=-fno-sanitize=all',
                 '-C', 'link-arg=-Wl,--hash-style=both']
        if 'CARGO_ENCODED_RUSTFLAGS' in env:
            env['CARGO_ENCODED_RUSTFLAGS'] = '\x1f'.join(filter(None, [env['CARGO_ENCODED_RUSTFLAGS'], *flags]))
        else:
            env['RUSTFLAGS'] = ' '.join(filter(None, [env.get('RUSTFLAGS', ''), *flags]))
        # Некоторые C-зависимости (jitterentropy в aws-lc) намеренно
        # компилируются с -O0. Отключаем UBSan на этапе компиляции тоже:
        # иначе после релизной линковки останутся импорты __ubsan_handle_*.
        for key in ('CFLAGS_armv7_unknown_linux_gnueabi', 'CXXFLAGS_armv7_unknown_linux_gnueabi'):
            env[key] = (env.get(key, '') + ' -femulated-tls -fno-sanitize=all').strip()
    run(cmd, env)
    so = os.path.join(out_dir(TIZEN), 'libmonoserver.so')
    if no_native_tls:
        check = runpy.run_path(os.path.join(RUST, 'tools', 'build-tizen40.py'))['check_server_so']
        check(so, no_native_tls=True)
    dest = os.path.join(TARGET, 'tizen-notls' if no_native_tls else 'tizen')
    os.makedirs(dest, exist_ok=True)
    shutil.copyfile(so, os.path.join(dest, 'libmonoserver.so'))
    print('==', os.path.join(dest, 'libmonoserver.so'), flush=True)


def build_android():
    ndk = os.environ.get('ANDROID_NDK_HOME') or os.environ.get('ANDROID_NDK_LATEST_HOME')
    if not ndk:
        raise SystemExit('нужен ANDROID_NDK_HOME')
    bin_dir = os.path.join(ndk, 'toolchains', 'llvm', 'prebuilt', 'linux-x86_64', 'bin')
    for target, abi, clang in ANDROID:
        env = dict(os.environ)
        key = target.upper().replace('-', '_')
        env['CARGO_TARGET_%s_LINKER' % key] = os.path.join(bin_dir, clang)
        env['CC_' + target.replace('-', '_')] = os.path.join(bin_dir, clang)
        env['AR_' + target.replace('-', '_')] = os.path.join(bin_dir, 'llvm-ar')
        run(['cargo', 'build', '--release', '--bin', 'MonoServer', '--target', target], env)
        # Из APK распаковываются только lib*.so — программа едет под этим именем
        dest = os.path.join(ROOT, 'android', 'app', 'src', 'main', 'jniLibs', abi)
        os.makedirs(dest, exist_ok=True)
        shutil.copyfile(os.path.join(TARGET, target, 'release', 'MonoServer'), os.path.join(dest, 'libmonoserver.so'))
        print('==', os.path.join(dest, 'libmonoserver.so'), flush=True)


def build_kernels():
    kernels = os.path.join(RUST, 'kernels')
    print('$ cargo build --release --target wasm32v1-none (rust/kernels)', flush=True)
    subprocess.check_call(['cargo', 'build', '--release', '--target', 'wasm32v1-none'], cwd=kernels)
    wasm = os.path.join(kernels, 'target', 'wasm32v1-none', 'release', 'monoserver_kernels.wasm')
    dest = os.path.join(ROOT, 'service', 'kernels', 'monoserver.kernels.wasm')
    os.makedirs(os.path.dirname(dest), exist_ok=True)
    shutil.copyfile(wasm, dest)
    print('==', dest, flush=True)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--version', help='версия x.y.z (по умолчанию из Cargo.toml)')
    ap.add_argument('--out', default=os.path.join(ROOT, 'dist'))
    ap.add_argument('--linux', action='store_true')
    ap.add_argument('--windows', action='store_true')
    ap.add_argument('--macos', action='store_true')
    ap.add_argument('--tizen-so', action='store_true')
    ap.add_argument('--tizen-so-no-tls', action='store_true')
    ap.add_argument('--android', action='store_true')
    ap.add_argument('--kernels', action='store_true')
    args = ap.parse_args()
    version = args.version or re.search(r'^version = "([^"]+)"', open(os.path.join(RUST, 'Cargo.toml'), encoding='utf-8').read(), re.M).group(1)
    if not re.match(r'^\d+\.\d+\.\d+$', version):
        raise SystemExit('версия должна быть вида 2.0.0: ' + version)
    # Версия службы (/echo, /version) — из Cargo.toml: подставить версию сборки
    cargo = os.path.join(RUST, 'Cargo.toml')
    text = open(cargo, encoding='utf-8').read()
    new = re.sub(r'^version = "[^"]+"', 'version = "%s"' % version, text, count=1, flags=re.M)
    if new != text:
        open(cargo, 'w', encoding='utf-8', newline='\n').write(new)
    os.makedirs(args.out, exist_ok=True)
    if args.linux:
        build_linux(version, args.out)
    if args.windows:
        build_windows(version, args.out)
    if args.macos:
        build_macos(version, args.out)
    if args.tizen_so:
        build_tizen_so()
    if args.tizen_so_no_tls:
        build_tizen_so(no_native_tls=True)
    if args.android:
        build_android()
    if args.kernels:
        build_kernels()


if __name__ == '__main__':
    main()
