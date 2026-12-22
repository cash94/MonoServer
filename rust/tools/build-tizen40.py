"""
MonoServer-Tizen.tpk/.wgt — MonoServer 2.0 (Rust, rqbit) для Samsung Tizen 4.0–5.5.

Отличие от MonoServer-Tizen6.wgt только в том, как служба получает .so: на
Tizen 4/5 UEP запрещает исполнять файл из пакета, поэтому rust/tizen40 грузит
libmonoserver.so в анонимную память (memfd+dlopen, запасной путь — свой
ELF-загрузчик). Страница app/ в TPK не входит; --wgt собирает прежний гибрид
(страница + служба) с той же службой.

  python rust/tools/build-tizen40.py --so libmonoserver.so [--version 2.0.12] [--out dist] [--wgt]

--so       libmonoserver.so armv7 soft-float (rust/tools/build.py --tizen-so)
--helper   готовый libtlshelper.so; без него собирается zig cc из tlshelper.c
--zig      путь к zig (по умолчанию из PATH) — для tlshelper.c
--wgt      ещё MonoServer-Tizen.wgt: страница запуска + эта же служба
--diagnostic  пакет с журналом этапов, сохраняющимся после аварии native-кода
--no-native-tls  требовать .so без PT_TLS и TLS-релокаций, не добавлять tlshelper
Нужен .NET SDK 8+ (Tizen.NET.Sdk уже в проекте).
"""
import argparse
import hashlib
import importlib.util
import os
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import zipfile

sys.dont_write_bytecode = True  # import tools/build.py не должен оставлять __pycache__

RUST = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ROOT = os.path.dirname(RUST)
PROJECT = os.path.join(RUST, 'tizen40')
BASE = 'MonoServer-Tizen'  # вместо C#-пакета 1.0.x/2.0.x (tools/build.py), имя то же ради постоянных ссылок

# Типы релокаций ARM, которые понимает rust/tizen40/ElfLoader.cs. Если сборка
# Rust начнёт генерировать другие (TPOFF32, IRELATIVE, ...), запасной путь
# перестанет работать — лучше узнать об этом при сборке, чем на телевизоре.
SUPPORTED_RELOCS = {0, 2, 17, 18, 21, 22, 23}


def elf_info(path):
    """PT_TLS (есть/нет), DT_HASH, типы релокаций ELF32 ARM — без pyelftools."""
    with open(path, 'rb') as f:
        data = f.read()
    if data[:4] != b'\x7fELF' or data[4] != 1 or data[5] != 1:
        raise SystemExit('%s: не ELF32 little-endian' % path)
    (e_type, e_machine) = struct.unpack_from('<HH', data, 16)
    if e_machine != 40 or e_type != 3:
        raise SystemExit('%s: не ARM ET_DYN (type=%d machine=%d)' % (path, e_type, e_machine))
    phoff, = struct.unpack_from('<I', data, 28)
    phentsize, phnum = struct.unpack_from('<HH', data, 42)
    loads = []
    dyn = None
    has_tls = False
    for i in range(phnum):
        p = phoff + i * phentsize
        p_type, p_offset, p_vaddr, p_paddr, p_filesz, p_memsz, p_flags, p_align = \
            struct.unpack_from('<8I', data, p)
        if p_type == 1:
            loads.append((p_vaddr, p_vaddr + p_filesz, p_offset))
        elif p_type == 2:
            dyn = p_vaddr
        elif p_type == 7:
            has_tls = True
    if dyn is None:
        raise SystemExit('%s: нет PT_DYNAMIC' % path)

    def off(va):
        for lo, hi, po in loads:
            if lo <= va < hi:
                return po + (va - lo)
        raise SystemExit('%s: адрес 0x%x вне PT_LOAD' % (path, va))

    tags = {}
    p = off(dyn)
    while True:
        tag, val = struct.unpack_from('<II', data, p)
        p += 8
        if tag == 0:
            break
        tags[tag] = val

    types = {}
    tables = []
    if 17 in tags and tags.get(18, 0):
        tables.append((tags[17], tags[18]))
    if 23 in tags and tags.get(2, 0):
        if tags.get(20) != 17:
            raise SystemExit('%s: DT_PLTREL не DT_REL' % path)
        tables.append((tags[23], tags[2]))
    for va, size in tables:
        p = off(va)
        for _ in range(size // 8):
            info, = struct.unpack_from('<I', data, p + 4)
            t = info & 0xff
            types[t] = types.get(t, 0) + 1
            p += 8
    imports = set()
    if all(tag in tags for tag in (4, 5, 6, 11)):
        count, = struct.unpack_from('<I', data, off(tags[4]) + 4)
        symtab, strtab = off(tags[6]), off(tags[5])
        for i in range(count):
            name, _, _, _, _, shndx = struct.unpack_from('<IIIBBH', data, symtab + i * tags[11])
            if name and shndx == 0:
                start = strtab + name
                imports.add(data[start:data.index(b'\0', start)].decode('ascii'))
    return {'tls': has_tls, 'hash': 4 in tags, 'relocs': types, 'imports': imports}


def check_helper(path):
    info = elf_info(path)
    if info['tls']:
        raise SystemExit('%s: в tlshelper есть PT_TLS — загрузчик его не примет' % path)
    bad = set(info['relocs']) - SUPPORTED_RELOCS
    if bad:
        raise SystemExit('%s: неподдерживаемые релокации %s' % (path, sorted(bad)))
    if not info['hash']:
        raise SystemExit('%s: нет DT_HASH' % path)
    return info


def check_server_so(path, no_native_tls=False):
    info = elf_info(path)
    if not info['hash']:
        raise SystemExit('%s: нет DT_HASH (нужен запасному ELF-загрузчику)' % path)
    bad = set(info['relocs']) - SUPPORTED_RELOCS
    if bad:
        raise SystemExit('%s: релокации %s не умеет rust/tizen40/ElfLoader.cs' % (path, sorted(bad)))
    if no_native_tls:
        native_tls_imports = {'__tls_get_addr', '___tls_get_addr'} & info['imports']
        if info['tls'] or {17, 18} & set(info['relocs']) or native_tls_imports:
            raise SystemExit('%s: остался нативный TLS (PT_TLS, TLS-релокация или __tls_get_addr)' % path)
        if '__emutls_get_address' in info['imports']:
            raise SystemExit('%s: не слинкован runtime для эмулируемого TLS (__emutls_get_address)' % path)
        sanitizer_prefixes = ('__ubsan_', '__asan_', '__hwasan_', '__msan_', '__tsan_', '__lsan_', '__sanitizer_')
        sanitizer_imports = sorted(name for name in info['imports'] if name.startswith(sanitizer_prefixes))
        if sanitizer_imports:
            raise SystemExit('%s: остались импорты санитайзеров: %s' % (path, ', '.join(sanitizer_imports)))
    return info


def build_helper(helper_src, zig, out):
    if zig:
        zig = [zig]
    elif importlib.util.find_spec('ziglang'):
        zig = [sys.executable, '-m', 'ziglang']  # pip install ziglang (CI): бинарника zig в PATH нет
    else:
        raise SystemExit('нужен zig (или укажите --helper с готовым libtlshelper.so)')
    cmd = zig + [
        'cc', '-target', 'arm-linux-gnueabi.2.17', '-O2', '-fPIC', '-shared',
        '-fno-stack-protector', '-Wl,--hash-style=both', '-pthread', helper_src, '-o', out,
    ]
    print('$', ' '.join(cmd), flush=True)
    env = os.environ.copy()
    env.setdefault('ZIG_GLOBAL_CACHE_DIR', os.path.join(os.path.dirname(out), 'zig-cache'))
    env.setdefault('ZIG_LOCAL_CACHE_DIR', os.path.join(os.path.dirname(out), 'zig-cache'))
    subprocess.check_call(cmd, env=env)
    return out


def load_wgt_builder():
    spec = importlib.util.spec_from_file_location('wgt_build', os.path.join(ROOT, 'tools', 'build.py'))
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--so', required=True, help='libmonoserver.so (armv7, glibc 2.17)')
    ap.add_argument('--helper', help='готовый libtlshelper.so (по умолчанию собирается zig)')
    ap.add_argument('--zig', help='путь к zig')
    ap.add_argument('--version', help='версия x.y.z (по умолчанию из rust/Cargo.toml)')
    ap.add_argument('--out', default=os.path.join(ROOT, 'dist'))
    ap.add_argument('--work', help='рабочий каталог (по умолчанию временный)')
    ap.add_argument('--wgt', action='store_true', help='ещё MonoServer-Tizen.wgt (страница + служба)')
    ap.add_argument('--diagnostic', action='store_true', help='диагностический пакет с сохранением последнего шага загрузки')
    ap.add_argument('--no-native-tls', action='store_true', help='требовать ELF без нативного TLS; пакет без libtlshelper.so')
    args = ap.parse_args()

    version = args.version or re.search(
        r'^version = "([^"]+)"', open(os.path.join(RUST, 'Cargo.toml'), encoding='utf-8').read(), re.M).group(1)
    if not re.match(r'^\d+\.\d+\.\d+$', version):
        raise SystemExit('версия должна быть вида 2.0.12: ' + version)
    if not os.path.exists(args.so):
        raise SystemExit('нет ' + args.so)
    if args.no_native_tls and args.helper:
        ap.error('--helper не используется вместе с --no-native-tls')

    os.makedirs(args.out, exist_ok=True)
    base = BASE + ('-NoTLS' if args.no_native_tls else '') + ('-Diag' if args.diagnostic else '')
    if args.work:
        work = os.path.abspath(args.work)
        os.makedirs(work, exist_ok=True)
    else:
        work = tempfile.mkdtemp()
    try:
        info = check_server_so(args.so, args.no_native_tls)
        print('libmonoserver.so: PT_TLS=%s, релокации %s' % (info['tls'], info['relocs']), flush=True)
        helper = None
        if not args.no_native_tls:
            helper = args.helper
            if helper:
                if not os.path.exists(helper):
                    raise SystemExit('нет ' + helper)
            else:
                zig = args.zig or shutil.which('zig')
                helper = build_helper(os.path.join(PROJECT, 'tlshelper.c'), zig,
                                      os.path.join(work, 'libtlshelper.so'))
            check_helper(helper)

        def prepare(proj):
            res = os.path.join(proj, 'res')
            os.makedirs(res, exist_ok=True)
            shutil.copyfile(args.so, os.path.join(res, 'libmonoserver.so'))
            if helper:
                shutil.copyfile(helper, os.path.join(res, 'libtlshelper.so'))
            if args.no_native_tls:
                open(os.path.join(res, 'monoserver-notls'), 'wb').close()
            if args.diagnostic:
                marker = 'monoserver-diag-notls' if args.no_native_tls else 'monoserver-diag'
                with open(args.so, 'rb') as binary:
                    build_id = version + ' ' + hashlib.sha256(binary.read()).hexdigest()
                with open(os.path.join(res, marker), 'w', encoding='ascii') as marker_file:
                    marker_file.write(build_id)

        wgt = load_wgt_builder()
        tpk_work = os.path.join(work, 'tpk')
        os.makedirs(tpk_work, exist_ok=True)
        tpk_path = wgt.build_tpk(version, tpk_work, service=PROJECT, prepare=prepare)

        # Пакет без подписей: сертификат Samsung привязан к DUID телевизора,
        # его подписывает тот, кто ставит (Apps2Samsung / Tizen Studio).
        by_name = os.path.join(args.out, '%s_%s.tpk' % (base, version))
        fixed = os.path.join(args.out, base + '.tpk')
        with zipfile.ZipFile(tpk_path) as src, zipfile.ZipFile(by_name, 'w', zipfile.ZIP_DEFLATED) as dst:
            for info in src.infolist():
                n = info.filename
                if n.endswith('/') or n == 'author-signature.xml' \
                        or re.match(r'signature\d+\.xml$', n):
                    continue
                dst.writestr(info, src.read(n))
        shutil.copyfile(by_name, fixed)
        print('==', by_name, flush=True)

        if args.wgt:
            wgt_work = os.path.join(work, 'wgt')
            os.makedirs(wgt_work, exist_ok=True)
            wgt.build_wgt(version, args.out, wgt_work, service=PROJECT, prepare=prepare, base=base)
    finally:
        if not args.work:
            shutil.rmtree(work, ignore_errors=True)


if __name__ == '__main__':
    main()
