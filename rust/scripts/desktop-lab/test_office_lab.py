"""Local-only tests for the B06/F01 synthetic office lab."""

from __future__ import annotations

import unittest

from office_lab import (
    APP_ALLOWLIST,
    FAULTS,
    MAX_FRAME_BYTES,
    MAX_RUNS,
    Halt,
    bounded_frame,
    execute_run,
    run_batch,
    verify_pdf,
)


class OfficeLabTests(unittest.TestCase):
    def test_synthetic_office_journey_and_reopen(self) -> None:
        result = execute_run(1)
        self.assertEqual(result["status"], "PASS_SYNTHETIC_ONLY")
        self.assertEqual(result["values"], [10, 20, 30])
        self.assertEqual(result["timeline"], [
            "calc_open", "agent_saved_25", "owner_takeover", "owner_corrected_20",
            "handback", "switch_text_editor", "note_saved", "switch_pdf_viewer",
            "pdf_export_approved_fixture", "independent_reopen_passed",
        ])
        self.assertEqual(result["artifacts"], ["corrected.ods", "review.txt", "approved-summary.pdf"])
        self.assertFalse(result["isolation_claim"])
        self.assertIn("no office app process launched", result["memory_subject"])
        self.assertLessEqual(result["frame"]["wire_bytes"], MAX_FRAME_BYTES)

    def test_canary_never_appears_in_report(self) -> None:
        result = run_batch(2)
        self.assertNotIn("HOST_CANARY_DO_NOT_EXPORT_27c847", str(result))
        self.assertEqual(result["passed"], 2)

    def test_every_injected_fault_halts_without_artifacts(self) -> None:
        for fault in FAULTS:
            if fault == "none":
                continue
            with self.subTest(fault=fault):
                result = execute_run(1, fault)
                self.assertEqual(result["status"], "HALTED")
                self.assertEqual(result["artifacts"], [])
                self.assertIn("halt_code", result)

    def test_bounded_frame_length_and_checksum(self) -> None:
        payload = bytes(range(256)) * 32
        frame, report = bounded_frame(payload, fault="none")
        self.assertEqual(report["declared_bytes"], len(payload))
        self.assertEqual(report["wire_bytes"], len(frame))
        for fault in ("stream-truncated", "stream-overflow"):
            with self.subTest(fault=fault), self.assertRaises(Halt):
                bounded_frame(payload, fault=fault)
        with self.assertRaises(Halt):
            bounded_frame(b"x" * MAX_FRAME_BYTES, fault="none")

    def test_pdf_active_content_and_wrong_text_fail_verification(self) -> None:
        from office_lab import build_pdf

        valid = build_pdf(["Corrected total: 30"])
        verify_pdf(valid, ["Corrected total: 30"])
        with self.assertRaises(Halt):
            verify_pdf(valid, ["Corrected total: 31"])
        with self.assertRaises(Halt):
            verify_pdf(valid + b" /JavaScript", ["Corrected total: 30"])
        with self.assertRaises(ValueError):
            run_batch(MAX_RUNS + 1)

    def test_report_marks_native_runs_pending_and_names_scope(self) -> None:
        report = run_batch(1)
        self.assertEqual(report["decision"], "PENDING_NATIVE_HOST_RUNS")
        self.assertEqual(report["scope"]["network"], False)
        self.assertEqual(report["scope"]["apps_launched"], [])
        self.assertEqual(tuple(report["scope"]["app_allowlist"]), APP_ALLOWLIST)
        self.assertFalse(report["scope"]["native_vsocks"])
        self.assertEqual(report["measurements"]["in_memory_frame_roundtrip_ms"]["samples"], 1)


if __name__ == "__main__":
    unittest.main()
