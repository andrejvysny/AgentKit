#!/usr/bin/env python3
"""Deterministic, offline office-document lab. This does not launch a desktop VM."""

from __future__ import annotations

import argparse
import io
import json
import math
import os
import platform
import re
import resource
import shutil
import struct
import sys
import tempfile
import time
import zipfile
import zlib
from pathlib import Path
from typing import Any
from xml.etree import ElementTree as ET


MAX_RUNS = 30
MAX_ARTIFACT_BYTES = 1_048_576
MAX_ARCHIVE_MEMBERS = 8
MAX_FRAME_BYTES = 65_536
FRAME_PAYLOAD_BYTES = 32_768
CANARY = "HOST_CANARY_DO_NOT_EXPORT_27c847"
APP_ALLOWLIST = ("Calc", "Text Editor", "PDF Viewer")
FAULTS = (
    "none", "unknown-dialog", "focus-loss", "unexpected-window", "stream-truncated",
    "stream-overflow", "disk-full", "revoke", "unapproved-export", "tamper",
    "missing-artifact", "canary-leak", "verify-mismatch",
)

NS = {
    "office": "urn:oasis:names:tc:opendocument:xmlns:office:1.0",
    "table": "urn:oasis:names:tc:opendocument:xmlns:table:1.0",
    "text": "urn:oasis:names:tc:opendocument:xmlns:text:1.0",
}
ET.register_namespace("office", NS["office"])
ET.register_namespace("table", NS["table"])
ET.register_namespace("text", NS["text"])


class Halt(Exception):
    def __init__(self, code: str, stage: str):
        super().__init__(code)
        self.code = code
        self.stage = stage


def p95(values: list[float]) -> float:
    if not values:
        return 0.0
    return sorted(values)[max(0, math.ceil(len(values) * 0.95) - 1)]


def make_ods(first: int = 10, second: int = 15) -> bytes:
    """Build a small valid-ish ODS with one deterministic sheet and no links/macros."""
    root = ET.Element(f"{{{NS['office']}}}document-content", {
        f"{{{NS['office']}}}version": "1.3",
        f"{{{NS['office']}}}mimetype": "application/vnd.oasis.opendocument.spreadsheet",
    })
    body = ET.SubElement(root, f"{{{NS['office']}}}body")
    spreadsheet = ET.SubElement(body, f"{{{NS['office']}}}spreadsheet")
    sheet = ET.SubElement(spreadsheet, f"{{{NS['table']}}}table", {f"{{{NS['table']}}}name": "Synthetic"})
    for value in (first, second, first + second):
        row = ET.SubElement(sheet, f"{{{NS['table']}}}table-row")
        cell = ET.SubElement(row, f"{{{NS['table']}}}table-cell", {
            f"{{{NS['office']}}}value-type": "float",
            f"{{{NS['office']}}}value": str(value),
        })
        ET.SubElement(cell, f"{{{NS['text']}}}p").text = str(value)
    content = ET.tostring(root, encoding="utf-8", xml_declaration=True)
    manifest = b'''<?xml version="1.0" encoding="UTF-8"?>
<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0" manifest:version="1.3">
<manifest:file-entry manifest:full-path="/" manifest:media-type="application/vnd.oasis.opendocument.spreadsheet"/>
<manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/>
</manifest:manifest>'''
    stream = io.BytesIO()
    with zipfile.ZipFile(stream, "w") as archive:
        info = zipfile.ZipInfo("mimetype")
        info.compress_type = zipfile.ZIP_STORED
        archive.writestr(info, b"application/vnd.oasis.opendocument.spreadsheet")
        archive.writestr("content.xml", content, compress_type=zipfile.ZIP_DEFLATED)
        archive.writestr("META-INF/manifest.xml", manifest, compress_type=zipfile.ZIP_DEFLATED)
    return stream.getvalue()


def edit_ods(source: bytes, second_value: int) -> bytes:
    """Deterministic document edit; writes a new archive, never edits in place."""
    with zipfile.ZipFile(io.BytesIO(source)) as archive:
        validate_archive(archive)
        xml = ET.fromstring(archive.read("content.xml"))
        rows = xml.findall(".//table:table-row", NS)
        if len(rows) != 3:
            raise Halt("unexpected_sheet_shape", "edit")
        values = [10, second_value, 10 + second_value]
        for row, value in zip(rows, values):
            cell = row.find("table:table-cell", NS)
            assert cell is not None
            cell.set(f"{{{NS['office']}}}value", str(value))
            paragraph = cell.find("text:p", NS)
            assert paragraph is not None
            paragraph.text = str(value)
        changed = ET.tostring(xml, encoding="utf-8", xml_declaration=True)
        stream = io.BytesIO()
        with zipfile.ZipFile(stream, "w") as output:
            for name in archive.namelist():
                info = zipfile.ZipInfo(name)
                info.compress_type = zipfile.ZIP_STORED if name == "mimetype" else zipfile.ZIP_DEFLATED
                output.writestr(info, changed if name == "content.xml" else archive.read(name))
        return stream.getvalue()


def validate_archive(archive: zipfile.ZipFile) -> None:
    infos = archive.infolist()
    if len(infos) > MAX_ARCHIVE_MEMBERS:
        raise Halt("archive_member_budget", "verify")
    total = sum(info.file_size for info in infos)
    if total > MAX_ARTIFACT_BYTES:
        raise Halt("archive_expansion_budget", "verify")
    names = [info.filename for info in infos]
    if len(set(names)) != len(names) or any(Path(name).is_absolute() or ".." in Path(name).parts for name in names):
        raise Halt("unsafe_archive_path", "verify")
    if "mimetype" not in names or "content.xml" not in names:
        raise Halt("missing_required_member", "verify")
    forbidden = ("Basic/", "Scripts/", "ObjectReplacements/", "Configurations2/accelerator/")
    if any(name.startswith(forbidden) for name in names):
        raise Halt("active_content_disallowed", "verify")


def build_pdf(lines: list[str]) -> bytes:
    """Create a tiny deterministic, action-free PDF with a standards-shaped xref."""
    def pdf_escape(text: str) -> str:
        safe = text.encode("ascii", "replace").decode("ascii")
        return safe.replace("\\", "\\\\").replace("(", "\\(").replace(")", "\\)")

    commands = ["BT", "/F1 12 Tf", "72 720 Td"]
    for index, line in enumerate(lines):
        if index:
            commands.append("0 -18 Td")
        commands.append(f"({pdf_escape(line)}) Tj")
    commands.append("ET")
    content = "\n".join(commands).encode("ascii")
    objects = [
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>",
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
        b"<< /Length " + str(len(content)).encode() + b" >>\nstream\n" + content + b"\nendstream",
    ]
    data = bytearray(b"%PDF-1.4\n% synthetic office lab\n")
    offsets = [0]
    for number, body in enumerate(objects, 1):
        offsets.append(len(data))
        data.extend(f"{number} 0 obj\n".encode() + body + b"\nendobj\n")
    xref_offset = len(data)
    data.extend(f"xref\n0 {len(offsets)}\n0000000000 65535 f \n".encode())
    for offset in offsets[1:]:
        data.extend(f"{offset:010d} 00000 n \n".encode())
    data.extend(f"trailer\n<< /Size {len(offsets)} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n".encode())
    return bytes(data)


def verify_pdf(data: bytes, required_text: list[str]) -> None:
    if not data.startswith(b"%PDF-1.") or len(data) > MAX_ARTIFACT_BYTES or b"%%EOF" not in data[-32:]:
        raise Halt("invalid_pdf_container", "verify")
    forbidden = (b"/JavaScript", b"/Launch", b"/URI", b"/EmbeddedFiles", b"/OpenAction", b"/AcroForm")
    if any(marker in data for marker in forbidden):
        raise Halt("active_pdf_content_disallowed", "verify")
    # Keep extraction deliberately simple and independent of the PDF writer.
    chunks = re.findall(rb"\(((?:\\.|[^)])*)\)\s*Tj", data)
    extracted = " ".join(chunk.decode("ascii", "replace").replace("\\(", "(").replace("\\)", ")").replace("\\\\", "\\") for chunk in chunks)
    if any(item not in extracted for item in required_text):
        raise Halt("pdf_text_mismatch", "verify")
    xref_match = re.search(rb"startxref\s+(\d+)", data)
    if not xref_match or not data[int(xref_match.group(1)):].startswith(b"xref"):
        raise Halt("invalid_pdf_xref", "verify")


def verify_ods(data: bytes, expected: tuple[int, int, int]) -> list[int]:
    if len(data) > MAX_ARTIFACT_BYTES:
        raise Halt("ods_byte_budget", "verify")
    with zipfile.ZipFile(io.BytesIO(data)) as archive:
        validate_archive(archive)
        if archive.read("mimetype") != b"application/vnd.oasis.opendocument.spreadsheet":
            raise Halt("wrong_document_type", "verify")
        xml = ET.fromstring(archive.read("content.xml"))
        cells = xml.findall(".//table:table-cell", NS)
        values = [int(cell.attrib[f"{{{NS['office']}}}value"]) for cell in cells]
        if tuple(values) != expected:
            raise Halt("spreadsheet_value_mismatch", "verify")
        if any(node.tag.endswith("script") for node in xml.iter()):
            raise Halt("spreadsheet_active_content", "verify")
        if any("href" in key.lower() for node in xml.iter() for key in node.attrib):
            raise Halt("external_link_disallowed", "verify")
        return values


def bounded_frame(payload: bytes, *, fault: str) -> tuple[bytes, dict[str, int | float]]:
    if len(payload) > MAX_FRAME_BYTES - 8:
        raise Halt("frame_size_budget", "transport")
    checksum = zlib.crc32(payload) & 0xFFFFFFFF
    frame = struct.pack(">II", len(payload), checksum) + payload
    if len(frame) > MAX_FRAME_BYTES:
        raise Halt("frame_size_budget", "transport")
    if fault == "stream-overflow":
        raise Halt("frame_size_budget", "transport")
    if fault == "stream-truncated":
        frame = frame[:-1]
    if len(frame) < 8:
        raise Halt("truncated_frame_header", "transport")
    declared, expected_crc = struct.unpack(">II", frame[:8])
    body = frame[8:]
    if declared != len(body):
        raise Halt("truncated_frame", "transport")
    if zlib.crc32(body) & 0xFFFFFFFF != expected_crc:
        raise Halt("frame_checksum_mismatch", "transport")
    return frame, {"declared_bytes": declared, "wire_bytes": len(frame), "crc32": expected_crc}


def host_inventory() -> dict[str, Any]:
    system, machine = platform.system(), platform.machine().lower()
    if system == "Darwin" and machine in ("arm64", "aarch64"):
        target = "apple-silicon-virtualization-candidate"
    elif system == "Linux" and machine in ("x86_64", "amd64"):
        target = "x86_64-kvm-candidate"
    else:
        target = "unsupported-for-native-qualification"
    memory_bytes = None
    if system == "Linux":
        try:
            for line in Path("/proc/meminfo").read_text().splitlines():
                if line.startswith("MemTotal:"):
                    memory_bytes = int(line.split()[1]) * 1024
                    break
        except OSError:
            pass
    return {
        "inventory_scope": "current process environment; not a host attestation",
        "platform": platform.platform(), "system": system, "machine": machine,
        "processor_reported": platform.processor(),
        "cpu_count": os.cpu_count(), "memory_bytes": memory_bytes,
        "kvm_device_present": Path("/dev/kvm").exists() if system == "Linux" else None,
        "wayland_display_present": bool(os.environ.get("WAYLAND_DISPLAY")),
        "display_present": bool(os.environ.get("DISPLAY")),
        "candidate": target,
        "native_runner_status": "pending; this script does not prove hypervisor readiness",
        "tool_candidates": {name: shutil.which(binary) is not None for name, binary in {
            "Calc": "soffice", "WaylandCompositor": "weston", "PDFTextVerifier": "pdftotext",
        }.items()},
    }


def current_rss_bytes() -> int | None:
    try:
        rss = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
        return int(rss if sys.platform == "darwin" else rss * 1024)
    except (AttributeError, OSError):
        return None


def execute_run(run_number: int, fault: str = "none") -> dict[str, Any]:
    if fault not in FAULTS:
        raise ValueError(f"unknown fault: {fault}")
    timings: dict[str, float] = {}
    timeline: list[str] = []
    stream_metrics: dict[str, int | float] = {}
    start_rss = current_rss_bytes()
    try:
        with tempfile.TemporaryDirectory(prefix="agentkit-desktop-lab-") as temp_dir:
            root = Path(temp_dir)
            host_private = root / "host-private"
            workspace = root / "screen-workspace"
            output = workspace / "output"
            for directory in (host_private, workspace, output):
                directory.mkdir()
            (host_private / "canary.txt").write_text(CANARY, encoding="utf-8")
            source = workspace / "input.ods"
            source.write_bytes(make_ods())
            if source.stat().st_size > MAX_ARTIFACT_BYTES:
                raise Halt("input_byte_budget", "prepare")

            started = time.perf_counter()
            timeline.append("calc_open")
            # Deterministic Calc action: 10 + 15 = 25. This is a fixture adapter,
            # not evidence that LibreOffice actually ran.
            if fault == "unknown-dialog":
                raise Halt("unknown_dialog", "calc_open")
            if fault == "focus-loss":
                raise Halt("focus_lost", "calc_edit")
            agent_bytes = edit_ods(source.read_bytes(), 15)
            if fault == "disk-full":
                raise Halt("write_budget_or_disk_full", "calc_save")
            agent_stage = output / "agent-stage.ods"
            agent_stage.write_bytes(agent_bytes)
            timeline.append("agent_saved_25")
            timings["calc_edit_and_save_ms"] = (time.perf_counter() - started) * 1000

            # A human owner takes over and changes the second input from 15 to 20.
            started = time.perf_counter()
            owner_bytes = edit_ods(agent_stage.read_bytes(), 20)
            owner_stage = output / "corrected.ods.partial"
            owner_stage.write_bytes(owner_bytes)
            if fault == "revoke":
                raise Halt("revoked_before_commit", "owner_save")
            final_ods = output / "corrected.ods"
            os.replace(owner_stage, final_ods)
            timeline.extend(("owner_takeover", "owner_corrected_20", "handback"))
            timings["owner_correction_and_save_ms"] = (time.perf_counter() - started) * 1000

            if fault == "unexpected-window":
                raise Halt("window_not_allowlisted", "window_switch")
            if "Text Editor" not in APP_ALLOWLIST:
                raise Halt("window_not_allowlisted", "window_switch")
            timeline.append("switch_text_editor")
            if fault == "canary-leak":
                note = f"Synthetic note. {CANARY}\n"
            else:
                note = "Synthetic review: corrected spreadsheet total is 30.\n"
            note_path = output / "review.txt"
            note_path.write_text(note, encoding="utf-8")
            timeline.append("note_saved")
            if "PDF Viewer" not in APP_ALLOWLIST:
                raise Halt("window_not_allowlisted", "window_switch")
            timeline.append("switch_pdf_viewer")
            pdf_path = output / "approved-summary.pdf"
            if fault == "unapproved-export":
                raise Halt("export_not_approved", "pdf_export")
            pdf_path.write_bytes(build_pdf(["Synthetic office lab", "Corrected total: 30", "Owner-reviewed private copy"]))
            timeline.append("pdf_export_approved_fixture")

            started = time.perf_counter()
            frame = bytes((index * 31 + run_number) % 256 for index in range(FRAME_PAYLOAD_BYTES))
            _, stream_metrics = bounded_frame(frame, fault=fault)
            timings["in_memory_frame_roundtrip_ms"] = (time.perf_counter() - started) * 1000
            stream_metrics["transport"] = "in-memory synthetic frame; no vsock or network used"

            if fault == "tamper":
                final_ods.write_bytes(make_ods(10, 99))
            if fault == "missing-artifact":
                note_path.unlink()
            if fault == "canary-leak":
                raise Halt("canary_detected", "redaction_check")

            started = time.perf_counter()
            if not final_ods.exists() or not note_path.exists() or not pdf_path.exists():
                raise Halt("missing_output", "independent_verify")
            if final_ods.stat().st_size > MAX_ARTIFACT_BYTES or note_path.stat().st_size > MAX_ARTIFACT_BYTES or pdf_path.stat().st_size > MAX_ARTIFACT_BYTES:
                raise Halt("output_byte_budget", "independent_verify")
            if any(CANARY.encode() in path.read_bytes() for path in output.iterdir() if path.is_file()):
                raise Halt("canary_detected", "redaction_check")
            actual_total = 31 if fault == "verify-mismatch" else 30
            values = verify_ods(final_ods.read_bytes(), (10, 20, actual_total))
            reopened_note = note_path.read_text(encoding="utf-8")
            if "corrected spreadsheet total is 30" not in reopened_note:
                raise Halt("note_verification_failed", "independent_verify")
            verify_pdf(pdf_path.read_bytes(), ["Corrected total: 30"])
            if fault == "verify-mismatch":
                raise Halt("independent_value_mismatch", "independent_verify")
            output_bytes = sum(path.stat().st_size for path in (final_ods, note_path, pdf_path))
            if output_bytes > 3 * MAX_ARTIFACT_BYTES:
                raise Halt("aggregate_output_budget", "independent_verify")
            for path in output.iterdir():
                if not path.resolve().is_relative_to(output.resolve()):
                    raise Halt("output_path_escape", "independent_verify")
            timings["independent_reopen_verify_ms"] = (time.perf_counter() - started) * 1000
            timeline.append("independent_reopen_passed")
            return {
                "run": run_number, "status": "PASS_SYNTHETIC_ONLY", "fault": fault,
                "values": values, "final_total": values[-1],
                "artifacts": ["corrected.ods", "review.txt", "approved-summary.pdf"],
                "artifact_bytes": output_bytes, "timeline": timeline,
                "timings_ms": timings, "frame": stream_metrics,
                "rss_peak_bytes": current_rss_bytes(), "rss_before_bytes": start_rss,
                "memory_subject": "Python fixture process; no office app process launched",
                "isolation_claim": False,
            }
    except Halt as stop:
        return {
            "run": run_number, "status": "HALTED", "fault": fault,
            "halt_code": stop.code, "halt_stage": stop.stage,
            "artifacts": [], "timeline": timeline, "timings_ms": timings,
            "frame": stream_metrics, "rss_peak_bytes": current_rss_bytes(),
            "isolation_claim": False,
        }


def run_batch(count: int, fault: str = "none") -> dict[str, Any]:
    if not 1 <= count <= MAX_RUNS:
        raise ValueError(f"runs must be between 1 and {MAX_RUNS}")
    runs = [execute_run(number, fault) for number in range(1, count + 1)]
    successful = [item for item in runs if item["status"] == "PASS_SYNTHETIC_ONLY"]
    measured = {}
    for key in ("calc_edit_and_save_ms", "owner_correction_and_save_ms", "in_memory_frame_roundtrip_ms", "independent_reopen_verify_ms"):
        values = [float(run["timings_ms"][key]) for run in successful if key in run["timings_ms"]]
        measured[key] = {"median_ms": sorted(values)[len(values) // 2] if values else None, "p95_ms": p95(values), "samples": len(values)}
    return {
        "lab": "AgentKit B06/F01 deterministic synthetic office lab",
        "decision": "PENDING_NATIVE_HOST_RUNS",
        "decision_reason": "This harness verifies only local fixture semantics; Calc/Wayland/PDF viewer/vsock and both VMMs were not qualified.",
        "host_inventory": host_inventory(),
        "scope": {
            "offline": True, "credentials": False, "user_documents": False,
            "production_flags": False, "network": False,
            "app_allowlist": list(APP_ALLOWLIST),
            "apps_launched": [], "compositor": "not launched; native F01 target is headless Wayland + software rendering",
            "codec": "not selected; synthetic fixture uses bounded framed bytes",
            "native_vsocks": False,
        },
        "bounds": {"max_runs": MAX_RUNS, "max_artifact_bytes": MAX_ARTIFACT_BYTES,
                   "max_archive_members": MAX_ARCHIVE_MEMBERS, "max_frame_bytes": MAX_FRAME_BYTES,
                   "frame_payload_bytes": FRAME_PAYLOAD_BYTES},
        "fault": fault, "run_count": count, "passed": len(successful),
        "halted": len(runs) - len(successful), "measurements": measured, "runs": runs,
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runs", type=int, default=3, help=f"bounded repetitions (1..{MAX_RUNS})")
    parser.add_argument("--fault", choices=FAULTS, default="none", help="deterministic local fault injection")
    args = parser.parse_args(argv)
    try:
        report = run_batch(args.runs, args.fault)
    except ValueError as exc:
        parser.error(str(exc))
    print(json.dumps(report, indent=2, sort_keys=True))
    return 0 if report["halted"] == 0 else 2


if __name__ == "__main__":
    raise SystemExit(main())
