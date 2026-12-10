// Writes <out>/report.json and <out>/report.md. The Markdown is the
// raw material for the evidence notes in docs/evidence/sandbox-sbx/; it
// is not itself evidence until a person has read the needs-review rows.

import { writeFileSync } from "node:fs";
import { join } from "node:path";

export function writeReport(out, report) {
  writeFileSync(
    join(out, "report.json"),
    `${JSON.stringify(report, null, 2)}\n`,
    { mode: 0o600 },
  );
  const lines = [
    `# Docker Sandboxes spikes, run ${report.run}`,
    "",
    `- Started ${report.started}, finished ${report.finished}`,
    `- Host: ${report.host.platform} ${report.host.arch}, ${report.host.os?.pretty ?? report.host.os?.id ?? ""} ${report.host.os?.version ?? ""}, kernel ${report.host.kernel}${report.host.kvm ? `, /dev/kvm ${report.host.kvm}` : ""}`,
    `- sbx: ${report.sbx.path}, version ${report.sbx.version ?? "unknown"}`,
    `- Harness commit: ${report.commit ?? "unknown"}; options: ${JSON.stringify(report.options)}`,
    `- Dry run: ${report.dryRun}`,
    `- Global state unchanged: ${report.globalDiff.length === 0 ? "yes" : "NO"}`,
    `- Cleanup leftovers: ${report.leftovers.length ? report.leftovers.join(", ") : "none"}`,
    "",
  ];
  for (const note of report.notes) lines.push(`> ${note}`);
  if (report.notes.length) lines.push("");
  for (const spike of report.spikes) {
    lines.push(`## ${spike.id}: ${spike.verdict}`, "", spike.question, "");
    lines.push("| Check | Required | Status | Detail |", "|---|---|---|---|");
    for (const c of spike.checks) {
      const detail = String(c.detail ?? "")
        .replace(/\|/g, "\\|")
        .replace(/\s+/g, " ");
      lines.push(
        `| ${c.id} | ${c.required ? "yes" : "no"} | ${c.status} | ${detail} |`,
      );
    }
    lines.push("");
  }
  if (report.globalDiff.length) {
    lines.push("## Global state changed", "");
    for (const d of report.globalDiff) {
      lines.push(`- ${d.key}: before \`${d.before}\`, after \`${d.after}\``);
    }
  }
  writeFileSync(join(out, "report.md"), `${lines.join("\n")}\n`, {
    mode: 0o600,
  });
}
