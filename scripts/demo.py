"""Run both binaries against a temporary offline library. Requires Python 3."""
from contextlib import contextmanager
from pathlib import Path
from tempfile import TemporaryDirectory
import http.client
import json
import os
import secrets
import shutil
import socket
import subprocess
import time

ROOT = Path(__file__).resolve().parents[1]
BINS = ROOT / "target/debug"


@contextmanager
def server(directory, binary, *args, **env):
    process = subprocess.Popen([BINS / binary, *args], cwd=directory,
                               env={**os.environ, **env}, start_new_session=True)
    try:
        yield process
    finally:
        if process.poll() is None:
            process.terminate()
            try:
                process.wait(timeout=8)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()


def api(directory, method, path):
    conn = http.client.HTTPConnection("localhost")
    with socket.socket(socket.AF_UNIX) as stream:
        stream.settimeout(60)
        stream.connect(str(directory / "data/annatarr.sock"))
        conn.sock = stream
        conn.request(method, "/api/v1/" + path)
        response = conn.getresponse()
        result = json.load(response)
        if response.status >= 400:
            raise RuntimeError(result)
        return result


def seed(directory):
    shutil.copy(ROOT / "config/annatarr.pkl", directory / "annatarr.pkl")
    for kind in ("show", "movie"):
        folder = directory / (kind + "-plugin")
        folder.mkdir()
        for filename in ("plugin.toml", kind + "_plugin.wasm"):
            shutil.copy(ROOT / "plugins" / folder.name / filename, folder / filename)
        (directory / kind).mkdir()
    (directory / "config.pkl").write_text('''amends "annatarr.pkl"
app { dry_run = true }
plugins {
  new { name = "show-plugin"; path = "show-plugin/show_plugin.wasm" }
  new { name = "movie-plugin"; path = "movie-plugin/movie_plugin.wasm" }
}
library {
  new { path = "show"; plugin = "show-plugin" }
  new { path = "movie"; plugin = "movie-plugin" }
}
''')
    for name in ("Glass.Harbor.S01E01", "Glass.Harbor.S01E02", "Glass.Harbor.S02E01",
                 "The.Orchard.S01E01", "Night.Train.S01E01"):
        (directory / "show" / (name + ".1080p.WEB-DL.mkv")).touch()
    for name in ("Winter.Station.2023", "Atlas.Road.2022", "A.Small.World.2024",
                 "Ember.Fall.2025", "Solar.Tide.2026"):
        (directory / "movie" / (name + ".1080p.BluRay.mkv")).touch()


def main():
    password = os.environ.get("ANNATARR_WEB_PASSWORD") or secrets.token_urlsafe(12)
    with TemporaryDirectory(prefix="annatarr-demo-") as tmp:
        directory = Path(tmp)
        seed(directory)
        print("Loading the offline library…", flush=True)
        with server(directory, "annatarr", "watch") as daemon:
            for _ in range(600):
                if daemon.poll() is not None:
                    raise RuntimeError("Daemon exited during startup")
                if (directory / "data/annatarr.sock").is_socket():
                    break
                time.sleep(.2)
            else:
                raise TimeoutError("Timed out starting the demo daemon")
            for library in api(directory, "GET", "libraries"):
                api(directory, "POST", f"libraries/{library['id']}/import")
            # Confirm the generated movie fixtures in this disposable demo.
            for movie in api(directory, "GET", "library-files?plugin=movie-plugin"):
                if movie["plugin_name"] == "movie-plugin":
                    api(directory, "POST", f"library-files/{movie['file_id']}/add")
            with server(directory, "annatarr-web", "--bind", "127.0.0.1:8088",
                        ANNATARR_WEB_USER="admin", ANNATARR_WEB_PASSWORD=password,
                        ANNATARR_DEMO_POSTERS=str(ROOT / "scripts/assets/demo-posters.png")) as web:
                time.sleep(.5)
                if web.poll() is not None:
                    raise RuntimeError("Web server failed to start. Is port 8088 in use?")
                print("Open http://127.0.0.1:8088 and sign in as admin.", flush=True)
                if not os.environ.get("ANNATARR_WEB_PASSWORD"):
                    print(f"Temporary password: {password}", flush=True)
                print("Press Ctrl+C to stop and discard the demo.", flush=True)
                while web.poll() is None and daemon.poll() is None:
                    time.sleep(.5)


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        pass
