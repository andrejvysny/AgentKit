import importlib.util
from pathlib import Path
import unittest

spec = importlib.util.spec_from_file_location("probe", Path(__file__).with_name("sandbox-host.py"))
probe = importlib.util.module_from_spec(spec)
spec.loader.exec_module(probe)


class Preflight(unittest.TestCase):
    def test_linux_requires_both_kvm_and_vmm(self):
        for distro in ("debian", "ubuntu"):
            for version, binary in [(12, "a"*64), (None, "b"*64), (11, "a"*64), (12, None)]:
                report = probe.inspect("Linux", "x86_64", distro, lambda: version,
                                       digest=lambda _: binary, which=lambda _: "/test")
                self.assertEqual(not report["blockers"], version == 12 and bool(binary))
                self.assertFalse(report["qualified"])

    def test_apple_requires_hypervisor_and_helper(self):
        for hv, helper in [(True, "a"*64), (False, "b"*64), (True, None)]:
            report = probe.inspect("Darwin", "arm64", None, hv=lambda: hv, digest=lambda _: helper)
            self.assertEqual(not report["blockers"], hv and bool(helper))
            self.assertFalse(report["qualified"])

    def test_no_fallback(self):
        for host in [("Darwin", "x86_64", None), ("Linux", "arm64", "ubuntu"),
                     ("Linux", "x86_64", "unknown")]:
            result = probe.inspect(*host)
            self.assertIsNone(result["backend"])
            self.assertEqual(result["preflight"], "blocked")

    def test_artifacts_require_absolute_regular_executable(self):
        self.assertIsNone(probe.artifact("."))
        self.assertIsNone(probe.artifact("/"))
        self.assertEqual(len(probe.artifact("/bin/sh")), 64)


if __name__ == "__main__":
    unittest.main()
