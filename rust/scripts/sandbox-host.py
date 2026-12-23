"""Non-destructive L00 host preflight. Never boots a VM or qualifies an image."""
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import stat
import subprocess
import sys


def kvm_version(device="/dev/kvm"):
    import fcntl
    try:
        # KVM_GET_API_VERSION on the KVM system descriptor, no VM created.
        with open(device, "r+b", buffering=0) as handle:
            if stat.S_ISCHR(os.fstat(handle.fileno()).st_mode):
                return fcntl.ioctl(handle.fileno(), 0xAE00)
    except OSError:
        pass
    return None


def apple_virtualization():
    try:
        result = subprocess.run(
            ["/usr/sbin/sysctl", "-n", "kern.hv_support"],
            capture_output=True, check=True, timeout=5,
        )
        return result.stdout.strip() == b"1"
    except (OSError, subprocess.SubprocessError):
        return False


def artifact(path):
    if not path or not Path(path).is_absolute() or not os.access(path, os.X_OK):
        return None
    try:
        target = Path(path).resolve(strict=True)
        if not target.is_file():
            return None
        with target.open("rb") as handle:
            sha = hashlib.sha256()
            for chunk in iter(lambda: handle.read(1024 * 1024), b""):
                sha.update(chunk)
            return sha.hexdigest()
    except (OSError, RuntimeError):
        return None


def inspect(system, machine, distro, kvm=kvm_version, hv=apple_virtualization,
            digest=artifact, which=shutil.which):
    errors = []
    backend = None
    binary = None
    if system == "Linux" and machine == "x86_64" and distro in ("ubuntu", "debian"):
        backend = "cloud-hypervisor"
        if kvm() != 12:
            errors.append("KVM API 12 unavailable")
        binary = digest(which("cloud-hypervisor"))
    elif system == "Darwin" and machine == "arm64":
        backend = "Virtualization.framework"
        if not hv():
            errors.append("Apple hypervisor unavailable")
        binary = digest(os.environ.get("AGENTKIT_MICROVM_HELPER"))
    else:
        errors.append("unsupported host")
    if backend and not binary:
        errors.append("missing executable VMM or helper")
    return dict(system=system, architecture=machine, distribution=distro,
                backend=backend, executableSha256=binary, blockers=errors,
                preflight="blocked" if errors else "ready_for_native_tests",
                qualified=False)


if __name__ == "__main__":
    distro = None
    if platform.system() == "Linux":
        try:
            distro = platform.freedesktop_os_release()["ID"]
        except (OSError, KeyError, AttributeError):
            pass
    report = inspect(platform.system(), platform.machine(), distro)
    print(json.dumps(report, indent=2))
    sys.exit(1 if report["blockers"] else 0)
