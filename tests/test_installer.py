"""Exercise the standalone installer with fake GitHub answers and real archives."""
import hashlib
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile
import unittest

INSTALLER = Path(__file__).resolve().parents[1] / "install.sh"
ARCHIVE = "hanzo-mcp-linux-amd64.tar.gz"

# A stand-in for curl that answers from files under $FIXTURES:
#   refs                       git's ref advertisement for the repo
#   releases/<tag>/<asset>     a published release asset
#   api-blocked                present: api.github.com answers 403, as it does
#                              once an address has spent its 60 anonymous calls
# Anything missing answers 404, and -f turns 4xx into exit 22, as curl does.
FAKE_CURL = r'''#!/usr/bin/env python3
import base64, json, os, pathlib, sys
root = pathlib.Path(os.environ["FIXTURES"])
args = sys.argv[1:]
url = next(a for a in args if a.startswith("https://"))
headers = [args[i + 1] for i, a in enumerate(args) if a == "-H"]
with (root / "requests").open("a") as out: out.write(json.dumps([url, headers]) + "\n")
releases = root / "releases"
published = sorted((t.name, a.name) for t in releases.glob("*") for a in t.glob("*"))
def body():
    bad_basic = base64.b64encode(b"x-access-token:expired-token").decode()
    if any("expired-token" in h or bad_basic in h for h in headers):
        return None
    if url.startswith("https://api.github.com/"):
        if (root / "api-blocked").exists(): return None
        path = url.split("/repos/hanzoai/mcp/", 1)[1]
        if path.startswith("releases/tags/"):
            tag = path.rsplit("/", 1)[1]
            names = [(100 + i, n) for i, (t, n) in enumerate(published) if t == tag]
            if not names: return None
            return json.dumps({"tag_name": tag, "assets": [
                {"id": i, "name": n} for i, n in names]}, indent=2).encode()
        if path.startswith("releases/assets/"):
            tag, name = published[int(path.rsplit("/", 1)[1]) - 100]
            return (releases / tag / name).read_bytes()
        return None
    if url.startswith("https://github.com/hanzoai/mcp.git/info/refs"):
        refs = root / "refs"
        return refs.read_bytes() if refs.exists() else None
    prefix = "https://github.com/hanzoai/mcp/releases/download/"
    if url.startswith(prefix):
        path = root / "releases" / url[len(prefix):]
        return path.read_bytes() if path.is_file() else None
    return None
data = body()
if data is None: sys.exit(22)
if "-I" in args: sys.exit(0)
if "-o" in args: pathlib.Path(args[args.index("-o") + 1]).write_bytes(data)
else: sys.stdout.buffer.write(data)
'''


def pkt(line):
    return f"{len(line) + 4:04x}{line}"


class InstallerTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.prefix = self.root / "installed"
        self.env = {
            **os.environ, "PATH": f"{self.bin}:{os.environ['PATH']}",
            "FIXTURES": str(self.root), "HANZO_INSTALL_REPO": "hanzoai/mcp",
            "HANZO_INSTALL_BIN": "hanzo-mcp", "HANZO_INSTALL_ALIAS": "mcp",
            "HANZO_INSTALL_PREFIX": str(self.prefix), "HANZO_VERSION": "",
            "HANZO_INSTALL_TOKEN": "", "GH_TOKEN": "", "GITHUB_TOKEN": "",
        }
        self.executable("gh", "#!/bin/sh\nexit 1\n")
        self.executable("uname", '#!/bin/sh\ncase "$1" in -s) echo Linux;; *) echo x86_64;; esac\n')
        self.executable("curl", FAKE_CURL)
        buffer = io.BytesIO()
        with tarfile.open(fileobj=buffer, mode="w:gz") as archive:
            contents = b"#!/bin/sh\necho native-mcp\n"
            member = tarfile.TarInfo("hanzo-mcp")
            member.size = len(contents)
            member.mode = 0o755
            archive.addfile(member, io.BytesIO(contents))
        self.archive = buffer.getvalue()
        self.checksum = f"{hashlib.sha256(self.archive).hexdigest()}  {ARCHIVE}\n"

    def executable(self, name, text):
        path = self.bin / name
        path.write_text(text)
        path.chmod(0o755)

    def tags(self, *tags):
        """Advertise refs the way github.com's smart HTTP does, peeled tags included."""
        sha = "a" * 40
        lines = [pkt("# service=git-upload-pack\n"), "0000",
                 pkt(f"{sha} HEAD\0multi_ack thin-pack side-band ofs-delta\n"),
                 pkt(f"{sha} refs/heads/main\n")]
        for tag in tags:
            lines += [pkt(f"{sha} refs/tags/{tag}\n"), pkt(f"{sha} refs/tags/{tag}^{{}}\n")]
        (self.root / "refs").write_text("".join(lines) + "0000")

    def release(self, tag, *targets, checksum=True):
        directory = self.root / "releases" / tag
        directory.mkdir(parents=True)
        for target in targets:
            name = f"hanzo-mcp-{target}.tar.gz"
            (directory / name).write_bytes(self.archive)
            if checksum:
                (directory / f"{name}.sha256").write_text(self.checksum.replace(ARCHIVE, name))

    def requests(self):
        path = self.root / "requests"
        return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []

    def install(self):
        return subprocess.run(["sh", str(INSTALLER)], env=self.env,
                              capture_output=True, text=True, timeout=15)

    def test_an_exhausted_api_limit_does_not_stop_an_install(self):
        # 60 anonymous REST calls an hour per address, shared by everyone behind
        # the same NAT: the anonymous install path makes none.
        (self.root / "api-blocked").touch()
        self.tags("v1.0.0")
        self.release("v1.0.0", "linux-amd64")
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("v1.0.0 linux-amd64", result.stdout)
        self.assertEqual([u for u, _ in self.requests() if "api.github.com" in u], [])

    def test_semver_beats_tag_order_and_skips_other_products(self):
        # MCP publishes JavaScript versions under v* in the same repository; they
        # carry no native archive.
        self.tags("rust-v1.9.9", "v8.0.0", "rust-v1.10.2", "rust-v2.0.0", "v9.0.0-beta.1")
        for tag in ("rust-v1.9.9", "rust-v1.10.2"):
            self.release(tag, "linux-amd64")
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("rust-v1.10.2 linux-amd64", result.stdout)
        self.assertEqual(subprocess.check_output([self.prefix / "mcp"], text=True), "native-mcp\n")

    def test_newest_release_without_this_platform_is_skipped(self):
        # hanzoai/cli v8.5.158 shipped darwin and linux-arm64 only, and hanzoai/mcp
        # rust-v1.1.23 linux only: the newest release is not the newest one a given
        # machine can install, and a half-uploaded release has a tarball and no sum.
        self.tags("v3.0.0", "v2.0.0", "v1.0.0")
        self.release("v3.0.0", "darwin-arm64", "linux-arm64")
        self.release("v2.0.0", "linux-amd64", checksum=False)
        self.release("v1.0.0", "linux-amd64")
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("v1.0.0 linux-amd64", result.stdout)

    def test_a_token_reads_a_private_repo_through_the_api(self):
        # A private repo answers 404 to anonymous refs and downloads, so the
        # token rides both: Basic on git's refs, Bearer on the API.
        self.env["GH_TOKEN"] = "ghp_fixture"
        self.tags("v2.0.0", "v1.0.0")
        self.release("v2.0.0", "darwin-arm64")
        self.release("v1.0.0", "linux-amd64")
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("v1.0.0 linux-amd64", result.stdout)
        refs = [h for u, h in self.requests() if "/info/refs" in u]
        self.assertEqual(refs, [["Authorization: Basic eC1hY2Nlc3MtdG9rZW46Z2hwX2ZpeHR1cmU="]])
        self.assertEqual([u for u, _ in self.requests() if u.startswith("https://github.com/hanzoai/mcp/releases")], [])

    def test_explicit_pin_skips_release_selection(self):
        self.env["HANZO_VERSION"] = "rust-v1.0.0"
        self.release("rust-v1.0.0", "linux-amd64")
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual([u for u, _ in self.requests() if "/info/refs" in u], [])

    def test_refuses_checksum_mismatch_before_installing(self):
        self.tags("v1.0.0")
        self.release("v1.0.0", "linux-amd64")
        (self.root / "releases" / "v1.0.0" / f"{ARCHIVE}.sha256").write_text(f"{'0' * 64}  {ARCHIVE}\n")
        result = self.install()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("checksum MISMATCH", result.stderr)
        self.assertFalse(self.prefix.exists())

    # A stand-in gh: signed in, and its `attestation verify` answers `verdict`
    # and records how it was asked. One that is `old` predates the command, as
    # Ubuntu's gh 2.45.0 does: `unknown command "attestation"`, exit 1.
    def signed_in_gh(self, verdict, old=False):
        attest = ('echo \'unknown command "attestation" for "gh"\' >&2; exit 1' if old else
                  f'[ "$3" = --help ] && {{ echo "  --source-ref string"; exit 0; }}; '
                  f'echo "$@" >> "{self.root}/gh-asked"; echo "no attestation matched" >&2; exit {verdict}')
        self.executable("gh", f"""#!/bin/sh
case "$1 $2" in
  "auth status") exit 0 ;;
  "auth token") exit 1 ;;
  "--version ") echo "gh version 2.45.0 (2024-03-04)"; exit 0 ;;
  "attestation verify") {attest} ;;
esac
exit 1
""")

    def test_an_attested_tool_is_verified_against_its_workflow_and_tag(self):
        self.env["HANZO_INSTALL_SIGNER"] = ".github/workflows/release.yml"
        self.signed_in_gh(0)
        self.tags("v1.0.0")
        self.release("v1.0.0", "linux-amd64")
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stderr)
        asked = (self.root / "gh-asked").read_text().split()
        self.assertIn("--signer-workflow", asked)
        self.assertEqual(asked[asked.index("--signer-workflow") + 1], "hanzoai/mcp/.github/workflows/release.yml")
        self.assertEqual(asked[asked.index("--source-ref") + 1], "refs/tags/v1.0.0")
        self.assertIn("provenance: hanzoai/mcp/.github/workflows/release.yml built", result.stdout)

    def test_an_attestation_that_does_not_match_refuses_the_install(self):
        self.env["HANZO_INSTALL_SIGNER"] = ".github/workflows/release.yml"
        self.signed_in_gh(1)
        self.tags("v1.0.0")
        self.release("v1.0.0", "linux-amd64")
        result = self.install()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("refusing to install", result.stderr)
        self.assertIn("no attestation matched", result.stderr, "gh's own reason is shown")
        self.assertFalse((self.prefix / "hanzo-mcp").exists())

    def test_a_gh_that_cannot_verify_says_so_and_does_not_refuse(self):
        # gh before `attestation verify --source-ref` cannot check anything: that is
        # an unchecked install, named with its version, never a tamper verdict.
        self.env["HANZO_INSTALL_SIGNER"] = ".github/workflows/release.yml"
        self.signed_in_gh(0, old=True)
        self.tags("v1.0.0")
        self.release("v1.0.0", "linux-amd64")
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("provenance not checked (gh version 2.45.0 (2024-03-04) cannot check an attestation's tag)", result.stdout)
        self.assertIn("--source-ref refs/tags/v1.0.0", result.stdout)
        self.assertFalse((self.root / "gh-asked").exists())

    def test_gh_with_signer_workflow_without_source_ref_verifies_workflow(self):
        # gh 2.49..2.66 (e.g. 2.65.0) supports `attestation verify --signer-workflow`
        # without `--source-ref`; non-strict installs verify the workflow cleanly.
        self.env["HANZO_INSTALL_SIGNER"] = ".github/workflows/release.yml"
        self.executable("gh", f"""#!/bin/sh
case "$1 $2" in
  "auth status") exit 0 ;;
  "auth token") exit 1 ;;
  "--version ") echo "gh version 2.65.0 (2025-01-06)"; exit 0 ;;
  "attestation verify")
    [ "$3" = --help ] && {{ echo "  --signer-workflow string"; exit 0; }}
    echo "$@" >> "{self.root}/gh-asked"
    exit 0 ;;
esac
exit 1
""")
        self.tags("v1.0.0")
        self.release("v1.0.0", "linux-amd64")
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stderr)
        asked = (self.root / "gh-asked").read_text().split()
        self.assertIn("--signer-workflow", asked)
        self.assertNotIn("--source-ref", asked)
        self.assertNotIn("provenance not checked", result.stdout)
        self.assertIn("provenance: hanzoai/mcp/.github/workflows/release.yml built", result.stdout)

    def test_an_attested_tool_installs_from_its_release_tags_only(self):
        # Its release workflow runs on vX.Y.Z and its ruleset guards v*: a higher
        # rust-v tag carrying the right asset names is no release of it.
        self.env["HANZO_INSTALL_SIGNER"] = ".github/workflows/release.yml"
        self.tags("rust-v9.9.9", "v1.0.0")
        self.release("rust-v9.9.9", "linux-amd64")
        self.release("v1.0.0", "linux-amd64")
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("v1.0.0 linux-amd64", result.stdout)
        self.assertNotIn("rust-v9.9.9", result.stdout)
        self.env["HANZO_VERSION"] = "rust-v9.9.9"
        result = self.install()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("rust-v9.9.9 is not a release tag of hanzoai/mcp (vX.Y.Z)", result.stderr)

    def test_without_a_signed_in_gh_the_install_says_provenance_was_not_checked(self):
        self.env["HANZO_INSTALL_SIGNER"] = ".github/workflows/release.yml"
        self.tags("v1.0.0")
        self.release("v1.0.0", "linux-amd64")
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("provenance not checked (needs a signed-in gh)", result.stdout)
        self.assertIn("gh attestation verify", result.stdout)
        self.assertIn("--source-ref refs/tags/v1.0.0", result.stdout)

    def test_no_stable_release_with_this_build_fails(self):
        self.tags("v2.0.0", "v1.0.0-rc.1")
        self.release("v1.0.0-rc.1", "linux-amd64")
        result = self.install()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("no stable release of hanzoai/mcp has a build for linux-amd64", result.stderr)

    def test_unreachable_refs_fail(self):
        result = self.install()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("could not list the tags of hanzoai/mcp", result.stderr)

    def test_replaces_existing_binary_atomically_with_new_inode(self):
        self.tags("v1.0.0")
        self.release("v1.0.0", "linux-amd64")
        self.prefix.mkdir(parents=True, exist_ok=True)
        existing = self.prefix / "hanzo-mcp"
        existing.write_bytes(b"#!/bin/sh\necho old-binary\n")
        existing.chmod(0o755)
        old_ino = existing.stat().st_ino
        # Keep the old binary open while upgrading (mirrors a running launch agent on macOS).
        with existing.open("rb") as running_fd:
            result = self.install()
            self.assertEqual(result.returncode, 0, result.stderr)
            new_stat = existing.stat()
            self.assertNotEqual(new_stat.st_ino, old_ino, "binary must be replaced atomically via rename (new inode)")
            self.assertEqual(new_stat.st_mode & 0o777, 0o755)
            self.assertEqual(running_fd.read(), b"#!/bin/sh\necho old-binary\n")
            self.assertEqual(list(self.prefix.glob("*.tmp.*")), [])

    def test_expired_gh_token_falls_back_to_anonymous_for_public_repo(self):
        # A stale or revoked `gh auth token` returns 401 on git-upload-pack if
        # sent; public repos should fall back to anonymous refs and downloads.
        self.executable("gh", '#!/bin/sh\ncase "$1 $2" in\n  "auth token") echo expired-token; exit 0 ;;\nesac\nexit 1\n')
        self.tags("v1.0.0")
        self.release("v1.0.0", "linux-amd64")
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("v1.0.0 linux-amd64", result.stdout)
        refs = [h for u, h in self.requests() if "/info/refs" in u]
        self.assertEqual(len(refs), 2)
        self.assertEqual(refs[1], [])


class NpmBinLauncherTests(unittest.TestCase):
    def test_launcher_prepends_bin_dir_to_path(self):
        launcher = Path(__file__).resolve().parents[1] / "npm" / "bin" / "hanzo.js"
        with tempfile.TemporaryDirectory() as tmp:
            bin_dir = Path(tmp) / "bin"
            bin_dir.mkdir()
            copied_launcher = bin_dir / "hanzo.js"
            copied_launcher.write_text(launcher.read_text())

            # Sibling companion tool in bin_dir (not in caller's PATH)
            mcp = bin_dir / "hanzo-mcp"
            mcp.write_text("#!/bin/sh\necho mcp-from-sibling-bin:$*\n")
            mcp.chmod(0o755)

            # Native hanzo binary that dispatches to `hanzo-mcp` via PATH lookup
            hanzo = bin_dir / "hanzo"
            hanzo.write_text("#!/bin/sh\nexec hanzo-mcp \"$@\"\n")
            hanzo.chmod(0o755)

            node_bin = shutil.which("node") or "node"
            env = dict(os.environ)
            # Ensure bin_dir is NOT in PATH before launching hanzo.js
            env["PATH"] = "/usr/bin:/bin"
            result = subprocess.run(
                [node_bin, str(copied_launcher), "status"],
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout.strip(), "mcp-from-sibling-bin:status")

    def test_launcher_preserves_case_insensitive_windows_path_key(self):
        launcher = Path(__file__).resolve().parents[1] / "npm" / "bin" / "hanzo.js"
        with tempfile.TemporaryDirectory() as tmp:
            bin_dir = Path(tmp) / "bin"
            bin_dir.mkdir()
            copied_launcher = bin_dir / "hanzo.js"
            copied_launcher.write_text(launcher.read_text())

            hanzo = bin_dir / "hanzo"
            hanzo.write_text(
                "#!/usr/bin/env python3\n"
                "import json, os\n"
                "keys = [k for k in os.environ if k.lower() == 'path']\n"
                "print(json.dumps({k: os.environ[k] for k in keys}))\n"
            )
            hanzo.chmod(0o755)

            # Simulate Windows-style `Path` key via node environment setup
            result = subprocess.run(
                [
                    "node",
                    "-e",
                    (
                        "for (const k of Object.keys(process.env)) {"
                        "  if (k.toLowerCase() === 'path') delete process.env[k];"
                        "}"
                        "process.env.Path = '/usr/bin:/bin';"
                        f"process.argv = ['node', {json.dumps(str(copied_launcher))}];"
                        f"require({json.dumps(str(copied_launcher))});"
                    ),
                ],
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            data = json.loads(result.stdout.strip())
            self.assertIn("Path", data)
            self.assertTrue(
                data["Path"].startswith(
                    (str(bin_dir) + os.pathsep, str(bin_dir.resolve()) + os.pathsep)
                ),
                data["Path"],
            )

    def test_launcher_lazily_installs_missing_companion_on_first_use(self):
        launcher = Path(__file__).resolve().parents[1] / "npm" / "bin" / "hanzo.js"
        with tempfile.TemporaryDirectory() as tmp:
            pkg_dir = Path(tmp)
            bin_dir = pkg_dir / "bin"
            bin_dir.mkdir()
            copied_launcher = bin_dir / "hanzo.js"
            copied_launcher.write_text(launcher.read_text())

            # Fake install.js that lazily creates requested binaries in bin/
            install_js = pkg_dir / "install.js"
            install_js.write_text(
                "const fs = require('node:fs');\n"
                "const path = require('node:path');\n"
                "const binDir = path.join(__dirname, 'bin');\n"
                "const map = { mcp: 'hanzo-mcp', gen: 'gen', engine: 'hanzo-engine', hanzo: 'hanzo' };\n"
                "for (const arg of process.argv.slice(2)) {\n"
                "  const name = map[arg] || arg;\n"
                "  const p = path.join(binDir, name);\n"
                "  fs.writeFileSync(p, `#!/bin/sh\\necho lazy-${name}:$*\\n`, { mode: 0o755 });\n"
                "}\n"
            )

            # Pre-install only `hanzo` (lightweight postinstall state)
            hanzo = bin_dir / "hanzo"
            hanzo.write_text("#!/bin/sh\nexec hanzo-mcp \"$@\"\n")
            hanzo.chmod(0o755)

            node_bin = shutil.which("node") or "node"
            env = dict(os.environ)
            env["PATH"] = "/usr/bin:/bin"
            result = subprocess.run(
                [node_bin, str(copied_launcher), "dev", "status"],
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertFalse((bin_dir / "dev").exists(), "legacy dev binary must not be lazily installed")
            self.assertTrue((bin_dir / "hanzo-mcp").exists(), "hanzo-mcp should be lazily installed")
            self.assertEqual(result.stdout.strip(), "lazy-hanzo-mcp:dev status")


class HanzodSystemIsolationTests(unittest.TestCase):
    def setUp(self):
        # System-mode unit generation strictly refuses /home/ paths; avoid
        # TMPDIR=/home/... overrides by staging this fixture under /tmp when present.
        tmp_base = "/tmp" if Path("/tmp").is_dir() else None
        self.directory = tempfile.TemporaryDirectory(dir=tmp_base)
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.prefix = self.root / "usr-local-bin"
        self.systemd_dir = self.root / "etc-systemd-system"
        self.user_systemd_dir = self.root / "user-systemd"
        self.state_dir = self.root / "var-lib-hanzo"
        self.run_dir = self.root / "run-hanzo"
        self.calls_log = self.root / "calls.log"
        self.user_db = self.root / "user-db"

        buffer = io.BytesIO()
        with tarfile.open(fileobj=buffer, mode="w:gz") as archive:
            contents = b"#!/bin/sh\necho hanzod\n"
            member = tarfile.TarInfo("hanzod")
            member.size = len(contents)
            member.mode = 0o755
            archive.addfile(member, io.BytesIO(contents))
        self.archive = buffer.getvalue()
        archive_name = "hanzod-linux-amd64.tar.gz"
        self.checksum = f"{hashlib.sha256(self.archive).hexdigest()}  {archive_name}\n"

        rel_dir = self.root / "releases" / "v1.0.0"
        rel_dir.mkdir(parents=True)
        (rel_dir / archive_name).write_bytes(self.archive)
        (rel_dir / f"{archive_name}.sha256").write_text(self.checksum)

        sha = "a" * 40
        lines = [
            pkt("# service=git-upload-pack\n"),
            "0000",
            pkt(f"{sha} HEAD\0multi_ack thin-pack side-band ofs-delta\n"),
            pkt(f"{sha} refs/heads/main\n"),
            pkt(f"{sha} refs/tags/v1.0.0\n"),
            pkt(f"{sha} refs/tags/v1.0.0^{{}}\n"),
        ]
        (self.root / "refs").write_text("".join(lines) + "0000")

        self.executable("gh", "#!/bin/sh\nexit 1\n")
        self.executable("uname", '#!/bin/sh\ncase "$1" in -s) echo Linux;; *) echo x86_64;; esac\n')
        self.executable(
            "curl",
            FAKE_CURL.replace("hanzoai/mcp", "hanzoai/node"),
        )
        self.executable(
            "systemctl",
            f'#!/bin/sh\necho "systemctl $*" >> "{self.calls_log}"\nexit 0\n',
        )
        self.executable(
            "chown",
            f'#!/bin/sh\necho "chown $*" >> "{self.calls_log}"\nexit 0\n',
        )
        self.executable(
            "getent",
            f'''#!/bin/sh
db="{self.user_db}"
case "$1" in
  group) grep -q "^account_group:$2$" "$db" 2>/dev/null ;;
  passwd) grep -q "^account_user:$2$" "$db" 2>/dev/null ;;
  *) exit 2 ;;
esac
''',
        )
        self.executable(
            "groupadd",
            f'''#!/bin/sh
echo "groupadd $*" >> "{self.calls_log}"
echo "account_group:hanzo" >> "{self.user_db}"
''',
        )
        self.executable(
            "useradd",
            f'''#!/bin/sh
echo "useradd $*" >> "{self.calls_log}"
echo "account_user:hanzo" >> "{self.user_db}"
''',
        )

        self.env = {
            **os.environ,
            "PATH": f"{self.bin}:{os.environ['PATH']}",
            "FIXTURES": str(self.root),
            "HANZO_INSTALL_REPO": "hanzoai/node",
            "HANZO_INSTALL_BIN": "hanzod",
            "HANZO_INSTALL_ALIAS": "hanzo-node",
            "HANZO_INSTALL_PREFIX": str(self.prefix),
            "HANZO_VERSION": "",
            "HANZO_INSTALL_TOKEN": "",
            "GH_TOKEN": "",
            "GITHUB_TOKEN": "",
            "HANZO_SYSTEMD_DIR": str(self.systemd_dir),
            "HANZO_USER_SYSTEMD_DIR": str(self.user_systemd_dir),
            "HANZO_STATE_DIR": str(self.state_dir),
            "HANZO_RUN_DIR": str(self.run_dir),
            "HANZO_SYSTEMD_FORCE_RELOAD": "1",
        }

    def executable(self, name, text):
        path = self.bin / name
        path.write_text(text)
        path.chmod(0o755)

    def set_euid(self, uid):
        self.executable(
            "id",
            f'#!/bin/sh\ncase "$1" in -u) echo {uid};; *) echo {uid};; esac\n',
        )

    def assert_hardened_unit_invariants(self, unit_text, expected_exec):
        lines = [line.strip() for line in unit_text.splitlines() if line.strip() and not line.strip().startswith("#")]
        for required in [
            "User=hanzo",
            "Group=hanzo",
            f"ExecStart={expected_exec}",
            "WorkingDirectory=/var/lib/hanzo",
            "StateDirectory=hanzo",
            "RuntimeDirectory=hanzo",
            "ProtectHome=true",
            "ProtectSystem=strict",
            "PrivateTmp=true",
            "NoNewPrivileges=true",
            "CapabilityBoundingSet=",
            "RestrictSUIDSGID=true",
            "LockPersonality=true",
            "ReadWritePaths=/var/lib/hanzo /run/hanzo",
            'Environment="HANZO_REMOTE_EXEC_REQUIRE_VM=1"',
            'Environment="HANZO_RESEARCH_ALLOW_WORKSPACE=0"',
            "WantedBy=multi-user.target",
        ]:
            self.assertIn(required, lines, f"missing `{required}` in unit:\n{unit_text}")
        self.assertNotIn("User=root", lines)
        self.assertNotIn("Group=root", lines)
        for line in lines:
            self.assertNotIn("/home/", line, f"unexpected /home/ path in unit line: {line}")

    def test_print_systemd_unit_emits_hardened_directives(self):
        self.set_euid(1000)
        env = {**self.env, "HANZO_INSTALL_PREFIX": "/usr/local/bin"}
        result = subprocess.run(
            ["sh", str(INSTALLER), "--print-systemd-unit"],
            env=env,
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assert_hardened_unit_invariants(result.stdout, "/usr/local/bin/hanzod")

    def test_privileged_install_creates_system_user_65500_and_hardened_unit_idempotently(self):
        self.set_euid(0)
        first = subprocess.run(
            ["sh", str(INSTALLER)],
            env=self.env,
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertEqual(first.returncode, 0, first.stderr)
        unit_file = self.systemd_dir / "hanzo.service"
        self.assertTrue(unit_file.is_file(), "hardened hanzo.service must be written")
        self.assertEqual(unit_file.stat().st_mode & 0o777, 0o644)
        self.assert_hardened_unit_invariants(unit_file.read_text(), f"{self.prefix}/hanzod")
        self.assertTrue(self.state_dir.is_dir())
        self.assertTrue(self.run_dir.is_dir())

        calls = self.calls_log.read_text().splitlines()
        self.assertIn("groupadd -g 65500 -r hanzo", calls)
        self.assertIn(
            "useradd -r -u 65500 -g 65500 -d /var/lib/hanzo -s /usr/sbin/nologin -M -c Hanzo Daemon hanzo",
            calls,
        )
        self.assertIn(f"chown 65500:65500 {self.state_dir} {self.run_dir}", calls)
        self.assertIn("systemctl daemon-reload", calls)
        self.assertIn("systemctl enable hanzo.service", calls)
        self.assertIn("systemctl restart hanzo.service", calls)

        # Second run must be idempotent and not attempt duplicate user/group creation.
        self.calls_log.unlink()
        second = subprocess.run(
            ["sh", str(INSTALLER)],
            env=self.env,
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertEqual(second.returncode, 0, second.stderr)
        calls_second = self.calls_log.read_text().splitlines()
        self.assertFalse(any(c.startswith("groupadd ") for c in calls_second))
        self.assertFalse(any(c.startswith("useradd ") for c in calls_second))
        self.assertEqual(list(self.systemd_dir.glob("*.tmp.*")), [])
        self.assert_hardened_unit_invariants(unit_file.read_text(), f"{self.prefix}/hanzod")

    def test_non_root_install_warns_clearly_and_skips_system_unit(self):
        self.set_euid(1000)
        result = subprocess.run(
            ["sh", str(INSTALLER)],
            env=self.env,
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("WARNING", result.stderr)
        self.assertIn("65500:65500", result.stderr)
        self.assertIn("--user", result.stderr)
        self.assertFalse((self.systemd_dir / "hanzo.service").exists())
        self.assertFalse(self.calls_log.exists())

    def test_explicit_user_flag_warns_clearly_and_writes_user_unit(self):
        self.set_euid(1000)
        result = subprocess.run(
            ["sh", str(INSTALLER), "--user"],
            env=self.env,
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("WARNING", result.stderr)
        self.assertIn("--user", result.stderr)
        self.assertIn("65500:65500", result.stderr)
        self.assertFalse((self.systemd_dir / "hanzo.service").exists())
        user_unit = self.user_systemd_dir / "hanzo.service"
        self.assertTrue(user_unit.is_file())
        body = user_unit.read_text()
        self.assertIn('Environment="HANZO_REMOTE_EXEC_REQUIRE_VM=1"', body)
        self.assertIn('Environment="HANZO_RESEARCH_ALLOW_WORKSPACE=0"', body)
        self.assertNotIn("User=", body)

    def test_system_mode_refuses_home_prefix_in_hardened_unit(self):
        self.set_euid(1000)
        env = {**self.env, "HANZO_INSTALL_PREFIX": "/home/alice/.local/bin"}
        result = subprocess.run(
            ["sh", str(INSTALLER), "--print-systemd-unit"],
            env=env,
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("/home", result.stderr)


if __name__ == "__main__":
    unittest.main()
