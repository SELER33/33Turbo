"""Optional offline end-to-end HLS/DASH playback test. Requires PyAV and libx264."""
import hashlib
import io
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Thread
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import av


SEGMENTS = 36


def encode(kind):
    # Each fragment contains 8 video frames or 15 AAC frames (320 ms).
    buf = io.BytesIO()
    options = {"movflags": "empty_moov+default_base_moof", "frag_duration": "320000"}
    with av.open(buf, "w", format="mp4", options=options) as mux:
        if kind == "video":
            stream = mux.add_stream("libx264", rate=25)
            ctx = stream.codec_context
            ctx.width, ctx.height, ctx.pix_fmt = 160, 96, "yuv420p"
            ctx.options = {"preset": "ultrafast", "tune": "zerolatency",
                           "x264-params": "keyint=8:min-keyint=8:scenecut=0:bframes=0"}
            count = SEGMENTS * 8
        else:
            stream = mux.add_stream("aac", rate=48000)
            stream.codec_context.layout = "mono"
            count = SEGMENTS * 15 - 1  # AAC encoder delay of one packet
        for i in range(count):
            if kind == "video":
                frame = av.VideoFrame(160, 96, "yuv420p")
                for j, plane in enumerate(frame.planes):
                    plane.update(bytes([128 if j else 20 + i % 200]) * plane.buffer_size)
                frame.pts = i
            else:
                frame = av.AudioFrame(format="fltp", layout="mono", samples=1024)
                frame.sample_rate, frame.pts = 48000, i * 1024
                frame.planes[0].update(bytes(frame.planes[0].buffer_size))
            mux.mux(stream.encode(frame))
        mux.mux(stream.encode(None))
    return buf.getvalue()


def add_track(files, kind, source):
    pos, starts = 0, []
    while pos < len(source):
        box = source[pos + 4:pos + 8]
        if box == b"mfra":
            break
        if box == b"moof":
            starts.append(pos)
        size = int.from_bytes(source[pos:pos + 4], "big")
        assert 8 <= size <= len(source) - pos
        pos += size
    assert len(starts) == SEGMENTS, (kind, len(starts))
    init = kind + ".mp4"
    files[init] = source[:starts[0]]
    playlist = f'#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n#EXT-X-MAP:URI="{init}"\n'
    codec = "avc1.42C00B" if kind == "video" else "mp4a.40.2"
    xml = (f'<AdaptationSet mimeType="{kind}/mp4"><Representation id="{kind}" '
           f'codecs="{codec}" bandwidth="128000"><SegmentList timescale="1000" '
           f'duration="320"><Initialization sourceURL="{init}"/>')
    for i, (begin, end) in enumerate(zip(starts, starts[1:] + [pos])):
        name = f"{kind}-{i}.m4s"
        files[name] = source[begin:end]
        playlist += f"#EXTINF:0.320,\n{name}\n"
        xml += f'<SegmentURL media="{name}"/>'
    files[kind + ".m3u8"] = (playlist + "#EXT-X-ENDLIST\n").encode()
    return xml + "</SegmentList></Representation></AdaptationSet>"


def decoded(data, kind):
    with av.open(io.BytesIO(data)) as movie:
        frames = []
        for frame in movie.decode(**{kind: 0}):
            # Exclude decoder-dependent padding from the fingerprint.
            if kind == "video":
                plane = frame.planes[0]
                raw = bytes(plane)
                pixels = b"".join(raw[y:y + frame.width] for y in
                                  range(0, frame.height * plane.line_size, plane.line_size))
                value = hashlib.sha256(pixels).digest()
            else:
                value = frame.samples
            frames.append((frame.pts * frame.time_base, value))
        assert frames and all(a[0] < b[0] for a, b in zip(frames, frames[1:]))
        return frames


def main(exe):
    files, reference = {}, {}
    mpd = '<MPD type="static" mediaPresentationDuration="PT11.52S"><Period>'
    for kind in ("video", "audio"):
        source = encode(kind)
        reference[kind] = decoded(source, kind)
        mpd += add_track(files, kind, source)
    files["test.mpd"] = (mpd + "</Period></MPD>").encode()
    files["test.m3u8"] = (
        b'#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",'
        b'NAME="Test",DEFAULT=YES,AUTOSELECT=YES,URI="audio.m3u8"\n'
        b'#EXT-X-STREAM-INF:BANDWIDTH=256000,RESOLUTION=160x96,AUDIO="a"\nvideo.m3u8\n')

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def do_GET(self):
            data = files.get(self.path[1:])
            if data is None:
                return self.send_error(404)
            self.send_response(200)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def log_message(self, *args):
            pass

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server, TemporaryDirectory() as tmp:
        Thread(target=server.serve_forever, daemon=True).start()
        try:
            for playlist in ("test.m3u8", "test.mpd"):
                url = f"http://127.0.0.1:{server.server_port}/{playlist}"
                out = Path(tmp) / (playlist + ".mp4")
                job = subprocess.run([exe, "get", url, "-o", str(out), "-t", "8", "--no-proxy"],
                                     cwd=tmp, env=dict(os.environ, TURBO_TEST_HOME=tmp),
                                     capture_output=True, timeout=45)
                assert job.returncode == 0, job.stderr.decode("utf8", errors="replace")
                assert b"TURBO_TEST_MOVE_CONFLICT" not in job.stderr
                for kind, expected in reference.items():
                    actual = decoded(out.read_bytes(), kind)
                    assert actual == expected, (playlist, kind, len(actual), len(expected))
                    print(playlist, kind, SEGMENTS, "fragments,", len(actual), "frames OK")
        finally:
            server.shutdown()


if __name__ == "__main__":
    main(str(Path(sys.argv[1]).resolve(strict=True)))
