#!/usr/bin/env python3
"""
Проверка обрыва больших файлов на 32-битных сборках MonoServer (исправлено в 2.0.4).

До 2.0.4 на armv7 (Tizen 6+, VIDAA, Android armeabi-v7a, linux-arm) поток файла
больше 4 ГБ обрывался в точке «размер − k·4 ГиБ»: сервер принимал её за конец
файла. Скрипт добавляет торрент на сервер, читает поток через эту точку и
говорит, прошёл ли он её. Плеер не нужен.

  python rust/tools/check-4gb.py http://192.168.1.50:8090 [--hash HASH] [--login L --password P]

По умолчанию — раздача, на которой ошибку нашли (Clayface 2026, 12.9 ГБ, точка
40.9 МБ от начала). Скачивает около 16 МБ, торрент потом закрывает.
"""
import argparse, base64, json, sys, time, urllib.request

ap = argparse.ArgumentParser()
ap.add_argument('server', help='адрес MonoServer, например http://192.168.1.50:8090')
ap.add_argument('--hash', default='dc54faa98483825afc61173fcff5a4128591ea5e')
ap.add_argument('--login')
ap.add_argument('--password')
ap.add_argument('--meta-timeout', type=float, default=120)
a = ap.parse_args()
base = a.server.rstrip('/')
auth = {}
if a.login:
    auth['Authorization'] = 'Basic ' + base64.b64encode(f'{a.login}:{a.password or ""}'.encode()).decode()


def api(path, body=None, timeout=15):
    req = urllib.request.Request(base + path, data=json.dumps(body).encode() if body is not None else None,
                                 headers=dict(auth, **{'Content-Type': 'application/json'}))
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return r.read()


def read_range(start, limit):
    """Сколько байт отдал сервер с позиции start (не больше limit) и почему остановился"""
    req = urllib.request.Request(f'{base}/stream/check.mkv?link={a.hash}&index=1&play',
                                 headers=dict(auth, Range=f'bytes={start}-'))
    got, why = 0, 'прочитано сколько нужно'
    try:
        with urllib.request.urlopen(req, timeout=60) as r:
            while got < limit:
                b = r.read(min(65536, limit - got))
                if not b:
                    why = 'сервер закончил ответ (EOF)'
                    break
                got += len(b)
    except Exception as e:  # обрыв соединения — тоже ответ
        why = f'ошибка: {e!r}'
    return got, why


try:
    info = json.loads(api('/api/info'))
    print('сервер:', info.get('version') or info)
except Exception as e:
    print('нет /api/info:', e)
try:
    print('версия:', api('/echo').decode().strip())
except Exception as e:
    sys.exit(f'сервер не отвечает: {e}')

api('/torrents', {'action': 'add', 'link': 'magnet:?xt=urn:btih:' + a.hash, 'save_to_db': False})
size, t0 = 0, time.time()
while time.time() - t0 < a.meta_timeout:
    try:
        fs = json.loads(api('/torrents', {'action': 'get', 'hash': a.hash})).get('file_stats') or []
        if fs:
            size = fs[0]['length']
            break
    except Exception:
        pass
    time.sleep(0.5)
if not size:
    sys.exit('метаданные не пришли — нет пиров?')
print(f'файл 1: {size} байт ({size / 2**30:.2f} ГиБ)')
if size <= 2**32:
    sys.exit('файл меньше 4 ГиБ — на нём ошибка не проявляется, возьмите другой --hash')

point = size % 2**32  # ближайшая к началу точка «размер − k·4 ГиБ»
start = max(0, point - (8 << 20))
print(f'точка обрыва старых версий: {point} байт ({point / 2**20:.1f} МиБ), читаю с {start}')
got, why = read_range(start, 16 << 20)
end = start + got
print(f'отдано {got} байт до {end} ({end / 2**20:.1f} МиБ): {why}')
try:
    api('/torrents', {'action': 'drop', 'hash': a.hash})
except Exception:
    pass
if end > point:
    print('OK: поток прошёл точку — исправление на месте')
else:
    print('ОШИБКА: поток оборвался до точки — на сервере старая версия (< 2.0.4)?')
    sys.exit(1)
