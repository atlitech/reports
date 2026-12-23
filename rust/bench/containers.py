"""What run.py and compare.py share: Docker, the machine, requests, and the size of images."""

import contextlib
import datetime
import fcntl
import hashlib
import json
import pathlib
import re
import subprocess
import sys
import tarfile
import tempfile
import zlib

BENCH = pathlib.Path(__file__).resolve().parent
RUST = BENCH.parent
REPOSITORY = RUST.parent
WORK = BENCH / "work"
FIXTURES = REPOSITORY / "benchmarks" / "fixtures"
SECCOMP = REPOSITORY / "deploy" / "seccomp" / "chromium.json"


def execute(command, timeout=600, **options):
    done = subprocess.run(command, capture_output=True, text=True, timeout=timeout, **options)
    if done.returncode:
        raise RuntimeError(
            f"{' '.join(map(str, command))[:300]}\nexit code {done.returncode}\n"
            f"{done.stdout[-1500:]}{done.stderr[-4000:]}"
        )
    return done.stdout


def docker(*arguments, **options):
    return execute(["docker", *map(str, arguments)], **options)


def docker_cpus():
    return int(docker("info", "--format", "{{.NCPU}}"))


def cpu_model():
    """Which processor this is. Cloud machines of one kind have different ones."""
    try:
        if sys.platform == "darwin":
            return execute(["sysctl", "-n", "machdep.cpu.brand_string"]).strip()
        fields = dict(re.findall(r"^(.+?)\s*:\s*(.+)$", execute(["lscpu"]), re.MULTILINE))
        return f"{fields.get('Vendor ID', '')} {fields.get('Model name', '?')}".strip()
    except (OSError, RuntimeError):
        return "unknown processor"


def remove(*names):
    subprocess.run(["docker", "rm", "--force", "--volumes", *names], capture_output=True, check=False)


def inspect(kind, name, template):
    return json.loads(docker(kind, "inspect", "--format", "{{json " + template + "}}", name))


def image_id(image):
    try:
        return inspect("image", image, ".Id")
    except RuntimeError:
        sys.exit(f"The image {image} does not exist.")


def settings(values):
    return [part for name, value in values.items() for part in ("--env", f"{name}={value}")]


def extract_tools(image):
    """Puts the measuring tools where containers of the servers can mount them from."""
    target = WORK / "bin"
    target.mkdir(parents=True, exist_ok=True)
    container = docker("create", image).strip()
    try:
        docker("cp", "--quiet", f"{container}:/tools/.", target)
    finally:
        remove(container)
    return target


def unix_time(text):
    """Docker's timestamps have nanoseconds, which datetime does not take."""
    return datetime.datetime.fromisoformat(re.sub(r"(\.\d{6})\d*", r"\1", text)).timestamp()


def image_urls(html):
    """The lengths of the data: image URLs that Chromium repeats in its network events."""
    return [len(url) for url in re.findall(r"""data:image/[^"')\s]+""", html)]


def request_body(fixture):
    """The request of benchmarks/Atli.Reports.Benchmarks.Load, escaped as most JSON writers do."""
    path = WORK / "bodies" / f"{fixture}.json"
    path.parent.mkdir(parents=True, exist_ok=True)
    options = {
        "paperSize": "a4",
        "margins": {"top": 0.4, "bottom": 0.4, "left": 0.4, "right": 0.4},
        "printBackground": True,
    }
    if fixture == "chart":
        options |= {"waitForSignal": "reportReady", "waitTimeoutSeconds": 20}
    html = (FIXTURES / f"{fixture}.html").read_text()
    path.write_text(json.dumps({"html": html, "options": options}, ensure_ascii=False))
    return path


@contextlib.contextmanager
def exclusive():
    """Waits for its turn: two timed runs at once would measure each other, whichever checkout they are from."""
    WORK.mkdir(exist_ok=True)
    with (pathlib.Path(tempfile.gettempdir()) / "rustexp-bench.lock").open("w") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            print("Waiting for another measurement on this machine to finish", file=sys.stderr, flush=True)
            fcntl.flock(lock, fcntl.LOCK_EX)
        yield


def layers(image):
    """The digests of the image's layers, uncompressed."""
    return [layer.removeprefix("sha256:") for layer in inspect("image", image, ".RootFS.Layers")]


def layer_sizes(image, wanted):
    """The sizes of the layers `wanted` as (tar, compressed tar), by digest. Compressing takes seconds for each."""
    known, found = set(layers(image)), {}
    with subprocess.Popen(["docker", "save", image], stdout=subprocess.PIPE) as save:
        with tarfile.open(fileobj=save.stdout, mode="r|", bufsize=1 << 20) as archive:
            for member in archive:
                digest = pathlib.PurePosixPath(member.name).name
                if not member.isfile() or digest in known - wanted:
                    continue
                stream = archive.extractfile(member)
                if digest in wanted:
                    found[digest] = measure_layer(stream)
                    continue
                # Docker with containerd's store saves layers as they were pulled, compressed and
                # named after that; the image lists them by the digest of their contents.
                with tempfile.TemporaryFile() as layer:
                    digest = unpack_layer(stream, layer)
                    if digest in wanted:
                        layer.seek(0)
                        found[digest] = measure_layer(layer)
    if wanted != set(found):
        raise RuntimeError(f"docker save {image} did not hold the layers {wanted - set(found)}")
    return found


def unpack_layer(stream, target):
    """Writes a possibly gzipped file to `target` uncompressed and returns the SHA-256 of that."""
    chunk = stream.read(1 << 20)
    unpacker = zlib.decompressobj(31) if chunk[:2] == b"\x1f\x8b" else None
    digest = hashlib.sha256()
    while chunk:
        data = unpacker.decompress(chunk) if unpacker else chunk
        digest.update(data)
        target.write(data)
        chunk = stream.read(1 << 20)
    return digest.hexdigest()


def measure_layer(stream):
    """The size of a layer's tar, and of the same tar as a registry would store it (gzip, level 6)."""
    packer = zlib.compressobj(6, zlib.DEFLATED, 31)
    size = packed = 0
    while chunk := stream.read(1 << 20):
        size += len(chunk)
        packed += len(packer.compress(chunk))
    return size, packed + len(packer.flush())
