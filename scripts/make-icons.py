"""Значки приложения из assets/logo.svg: src-tauri/icons (ico и png).

Каждый размер рисуется отдельно (headless Edge, canvas), а не уменьшается из большого: Windows ужимает 256x256 до
16-32 грубо, и края становились рваными. Мелкие (до 24 px) — упрощённый рисунок: тонкие линии глобуса там сливаются.
Запуск: python scripts/make-icons.py
"""
import base64, http.server, json, os, struct, subprocess, tempfile, threading
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
OUT = ROOT / "src-tauri" / "icons"
SIZES = [16, 20, 24, 28, 32, 36, 40, 48, 56, 64, 72, 80, 96, 128, 256]
EDGE = next(p for p in (Path(os.environ[v]) / "Microsoft/Edge/Application/msedge.exe" for v in ("ProgramFiles(x86)", "ProgramFiles")) if p.exists())

SHIELD = "M54 16 L84 27 Q87 28 87 31 L87 50 Q87 77 54 92 Q21 77 21 50 L21 31 Q21 28 24 27 Z"


def small(n):
    """Щит крупнее, глобус — круг с двумя линиями."""
    w = 8.5 if n <= 20 else 7.5
    return f'''<svg xmlns="http://www.w3.org/2000/svg" viewBox="9 8 90 92" width="{n}" height="{n}">
<path d="{SHIELD}" fill="none" stroke="#fff" stroke-width="13" stroke-linejoin="round"/><path d="{SHIELD}" fill="#8a75d8"/>
<g fill="none" stroke="#fff" stroke-width="{w}" stroke-linecap="round"><circle cx="54" cy="51" r="20"/><path d="M36 51H72M54 33V69"/></g></svg>'''


def large(n):
    return (ROOT / "assets" / "logo.svg").read_text(encoding="utf-8").replace('width="1024" height="1024"', f'width="{n}" height="{n}"')


def render(items):
    page = "<script>(async()=>{const S=" + json.dumps(items) + """;const R=[];for(const [n,svg] of S){const i=new Image();
i.src='data:image/svg+xml;base64,'+svg;await i.decode();const c=document.createElement('canvas');c.width=c.height=n;c.getContext('2d').drawImage(i,0,0,n,n);
R.push([n,c.toDataURL('image/png').split(',')[1]])}await fetch('/done',{method:'POST',body:JSON.stringify(R)})})()</script>"""
    got, ready = {}, threading.Event()

    class H(http.server.BaseHTTPRequestHandler):
        def log_message(self, *a): pass
        def do_GET(self):
            self.send_response(200); self.send_header("Content-Type", "text/html"); self.end_headers(); self.wfile.write(page.encode())
        def do_POST(self):
            got.update({n: base64.b64decode(p) for n, p in json.loads(self.rfile.read(int(self.headers["Content-Length"])))})
            self.send_response(204); self.end_headers(); ready.set()

    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as profile:
        p = subprocess.Popen([str(EDGE), "--headless=new", "--disable-gpu", "--no-first-run", f"--user-data-dir={profile}", f"http://127.0.0.1:{srv.server_port}/"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        ok = ready.wait(30)
        p.terminate(); p.wait(10)
    srv.shutdown()
    assert ok, "Edge не ответил"
    return got


def main():
    b64 = lambda s: base64.b64encode(s.encode()).decode()
    png = render([[n, b64(small(n) if n <= 24 else large(n))] for n in SIZES + [512]])
    head, body = struct.pack("<HHH", 0, 1, len(SIZES)), b""
    offset = 6 + 16 * len(SIZES)
    for n in SIZES:
        head += struct.pack("<BBBBHHII", n % 256, n % 256, 0, 0, 1, 32, len(png[n]), offset + len(body))
        body += png[n]
    (OUT / "icon.ico").write_bytes(head + body)
    for name, n in (("32x32.png", 32), ("128x128.png", 128), ("128x128@2x.png", 256), ("icon.png", 512)):
        (OUT / name).write_bytes(png[n])
    print("готово:", ", ".join(map(str, SIZES)))


if __name__ == "__main__":
    main()
