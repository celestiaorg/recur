# Recur's image for Firecrab (src/firecrab.rs), built as root in a VM of debian:13 that reaches the
# internet, with the host in /tmp/host.tar.gz and the setup (image/incus.sh and the files it needs)
# on standard input: Debian 13 by mmdebstrap, with an ssh server for Firecrab's root login and no
# init of its own, which Firecrab adds. Firecrab imports from registries only, so it is served at
# port 5000 of this VM as an OCI image of one layer, until the VM is deleted.
set -e
export DEBIAN_FRONTEND=noninteractive
i=0
until apt-get update -qq; do
  i=$((i + 1)); [ $i -lt 20 ] || { echo "the build has no network"; exit 1; }; sleep 3
done
apt-get install -y -qq --no-install-recommends mmdebstrap python3 ca-certificates debian-archive-keyring >/dev/null
rm -rf /build && mkdir /build
cat > /build/setup.sh
mmdebstrap --variant=minbase --include=ca-certificates,openssh-server \
  --customize-hook='copy-in /build/setup.sh /tmp/host.tar.gz /tmp' \
  --customize-hook='chroot "$1" sh -e /tmp/setup.sh' \
  --customize-hook='rm -f "$1/tmp/setup.sh" "$1"/etc/ssh/ssh_host_*' \
  trixie /build/rootfs.tar
rm -f /tmp/host.tar.gz
cat > /build/registry.py <<'RECUR_END'
import hashlib, http.server, json, os, shutil, sys

path, arch = sys.argv[1], sys.argv[2]
h = hashlib.sha256()
with open(path, "rb") as f:
    for b in iter(lambda: f.read(1 << 20), b""):
        h.update(b)
layer, size = "sha256:" + h.hexdigest(), os.path.getsize(path)
digest = lambda b: "sha256:" + hashlib.sha256(b).hexdigest()
config = json.dumps({"architecture": arch, "os": "linux",
    "config": {"Cmd": ["/bin/sh", "-c", "sleep infinity"]},
    "rootfs": {"type": "layers", "diff_ids": [layer]}}).encode()
manifest = json.dumps({"schemaVersion": 2, "mediaType": "application/vnd.oci.image.manifest.v1+json",
    "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": digest(config), "size": len(config)},
    "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar", "digest": layer, "size": size}]}).encode()

class Registry(http.server.BaseHTTPRequestHandler):
    def head(self, n, kind, d):
        self.send_response(200)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(n))
        self.send_header("Docker-Content-Digest", d)
        self.end_headers()

    def small(self, b, kind):
        self.head(len(b), kind, digest(b))
        if self.command == "GET":
            self.wfile.write(b)

    def do_GET(self):
        p = self.path
        if p == "/v2/":
            return self.small(b"{}", "application/json")
        if "/manifests/" in p:
            return self.small(manifest, "application/vnd.oci.image.manifest.v1+json")
        if p.endswith("/blobs/" + digest(config)):
            return self.small(config, "application/octet-stream")
        if p.endswith("/blobs/" + layer):
            self.head(size, "application/octet-stream", layer)
            if self.command == "GET":
                with open(path, "rb") as f:
                    shutil.copyfileobj(f, self.wfile, 1 << 20)
            return
        self.send_response(404)
        self.end_headers()

    do_HEAD = do_GET

http.server.ThreadingHTTPServer(("0.0.0.0", 5000), Registry).serve_forever()
RECUR_END
setsid python3 /build/registry.py /build/rootfs.tar "$(dpkg --print-architecture)" </dev/null >/build/registry.log 2>&1 &
i=0
until python3 -c 'import urllib.request; urllib.request.urlopen("http://127.0.0.1:5000/v2/")' 2>/dev/null; do
  i=$((i + 1)); [ $i -lt 600 ] || { cat /build/registry.log; exit 1; }; sleep 1
done
