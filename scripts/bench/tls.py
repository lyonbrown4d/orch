"""Ephemeral test CA with a leaf scoped to the loopback listener."""
import os
import shutil
import subprocess


def certificates(root):
    if os.name == "nt":
        program = shutil.which("openssl.exe")
        if not program:
            raise RuntimeError("add OpenSSL to PATH for the temporary TLS test")
        env = {k: os.environ[k] for k in ("PATH", "SystemRoot", "TEMP") if k in os.environ}
    else:
        program = "/usr/bin/openssl"
        env = {"PATH": "/usr/bin:/bin"}

    # Some standalone Windows OpenSSL distributions ship no default config.
    # All subjects and extensions below belong to this disposable fixture.
    config = root / "openssl.cnf"
    config.write_text("[req]\ndistinguished_name=dn\n[dn]\n", encoding="ascii")
    env["OPENSSL_CONF"] = str(config)

    def openssl(*args):
        subprocess.run([program, *args], cwd=root, check=True,
                       stdin=subprocess.DEVNULL, timeout=15, env=env, stdout=subprocess.DEVNULL)
    new = ["req", "-new", "-nodes", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256"]
    openssl(*new, "-x509", "-days", "1", "-subj", "/CN=orch-test-ca",
            "-addext", "basicConstraints=critical,CA:TRUE", "-addext", "keyUsage=critical,keyCertSign",
            "-keyout", "ca.key", "-out", "ca.pem")
    openssl(*new, "-subj", "/CN=orch-test", "-keyout", "server.key", "-out", "server.csr")
    (root / "server.ext").write_text(
        "basicConstraints=critical,CA:FALSE\nsubjectAltName=IP:127.0.0.1\n"
        "extendedKeyUsage=serverAuth\nkeyUsage=critical,digitalSignature\n")
    openssl("x509", "-req", "-in", "server.csr", "-CA", "ca.pem", "-CAkey", "ca.key",
            "-CAcreateserial", "-days", "1", "-extfile", "server.ext", "-out", "server.pem")
    (root / "ca.key").unlink()
