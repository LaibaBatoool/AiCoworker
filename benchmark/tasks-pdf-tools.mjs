// PDF tool tasks (create_pdf / stamp_pdf). Merged into TASKS by bench.mjs.
// The reader below follows Root -> Pages -> Kids -> Contents (classic xref
// tables), inflates FlateDecode content streams and collects the text of
// every Tj/TJ/'/" string, so verifiers check what is really ON each page.
import fs from "node:fs";
import path from "node:path";
import zlib from "node:zlib";

const pass = (reason = "ok") => ({ status: "PASS", reason });
const fail = (reason) => ({ status: "FAIL", reason });
const inconclusive = (reason) => ({ status: "INCONCLUSIVE", reason });

function agentSaidDone(w) {
  try { return JSON.parse(fs.readFileSync(path.join(w, "..", "agent_trace.json"), "utf8")).status === "done"; } catch { return false; }
}
const missing = (w, what) =>
  agentSaidDone(w) ? fail(`FALSE COMPLETION: agent reported done but ${what}`) : inconclusive(`${what} — agent did not run or did not finish`);

// ---- writer: one page per label (same style as tasks-pdf.mjs)
function writePdf(file, labels) {
  const objs = [];
  const add = (body) => { objs.push(body); return objs.length; };
  const catalog = add(null), pages = add(null);
  const font = add("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>");
  const kids = [];
  for (const label of labels) {
    const content = `BT /F1 24 Tf 72 700 Td (${label}) Tj ET`;
    const c = add(`<< /Length ${content.length} >>\nstream\n${content}\nendstream`);
    kids.push(add(`<< /Type /Page /Parent ${pages} 0 R /MediaBox [0 0 595 842] /Resources << /Font << /F1 ${font} 0 R >> >> /Contents ${c} 0 R >>`));
  }
  objs[catalog - 1] = `<< /Type /Catalog /Pages ${pages} 0 R >>`;
  objs[pages - 1] = `<< /Type /Pages /Kids [${kids.map((k) => `${k} 0 R`).join(" ")}] /Count ${kids.length} >>`;
  let out = "%PDF-1.4\n";
  const offsets = [];
  objs.forEach((body, i) => { offsets.push(out.length); out += `${i + 1} 0 obj\n${body}\nendobj\n`; });
  const xref = out.length;
  out += `xref\n0 ${objs.length + 1}\n0000000000 65535 f \n` + offsets.map((o) => `${String(o).padStart(10, "0")} 00000 n \n`).join("");
  out += `trailer\n<< /Size ${objs.length + 1} /Root ${catalog} 0 R >>\nstartxref\n${xref}\n%%EOF\n`;
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, out, "latin1");
}

// ---- reader: text per page, or { error }
function stringsIn(content) {
  const out = [];
  let i = 0;
  while (i < content.length) {
    const c = content[i];
    if (c === "%") { while (i < content.length && content[i] !== "\n" && content[i] !== "\r") i++; continue; }
    if (c === "(") {
      let depth = 1, s = "";
      i++;
      while (i < content.length && depth > 0) {
        const ch = content[i];
        if (ch === "\\") {
          const n = content[i + 1];
          const map = { n: "\n", r: "\r", t: "\t", b: "\b", f: "\f", "(": "(", ")": ")", "\\": "\\" };
          if (n in map) { s += map[n]; i += 2; continue; }
          const oct = content.slice(i + 1, i + 4).match(/^[0-7]{1,3}/);
          if (oct) { s += String.fromCharCode(parseInt(oct[0], 8)); i += 1 + oct[0].length; continue; }
          i += 2; continue;
        }
        if (ch === "(") depth++;
        if (ch === ")") { depth--; if (depth === 0) break; }
        s += ch; i++;
      }
      out.push(s); i++; continue;
    }
    if (c === "<" && content[i + 1] !== "<") {
      const end = content.indexOf(">", i);
      const hex = content.slice(i + 1, end).replace(/\s+/g, "");
      out.push(Buffer.from(hex.length % 2 ? hex + "0" : hex, "hex").toString("latin1"));
      i = end + 1; continue;
    }
    i++;
  }
  return out;
}

function pdfPagesText(file) {
  if (!fs.existsSync(file)) return { error: "missing" };
  const buf = fs.readFileSync(file);
  const raw = buf.toString("latin1");
  const objs = {};
  for (const m of raw.matchAll(/(\d+)\s+(\d+)\s+obj\b/g)) {
    const start = m.index + m[0].length;
    const end = raw.indexOf("endobj", start);
    if (end > 0) objs[m[1]] = { start, end };
  }
  const body = (id) => (objs[id] ? raw.slice(objs[id].start, objs[id].end) : null);
  const stream = (id) => {
    const o = objs[id];
    if (!o) return null;
    const txt = raw.slice(o.start, o.end);
    const s = txt.indexOf("stream");
    if (s < 0) return null;
    let from = o.start + s + 6;
    if (raw[from] === "\r") from++;
    if (raw[from] === "\n") from++;
    const to = o.start + txt.lastIndexOf("endstream");
    let data = buf.subarray(from, to);
    if (/\/Filter\s*\/FlateDecode|\/Filter\s*\[\s*\/FlateDecode\s*\]/.test(txt.slice(0, s))) {
      try { data = zlib.inflateSync(data); } catch { try { data = zlib.inflateSync(data.subarray(0, data.length - 1)); } catch { throw new Error(`content ${id} can't be inflated`); } }
    } else if (/\/Filter/.test(txt.slice(0, s))) throw new Error(`content ${id} uses an unsupported filter`);
    return data.toString("latin1");
  };
  const root = (raw.match(/\/Root\s+(\d+)\s+\d+\s+R/g) || []).pop()?.match(/(\d+)/)[1];
  if (!root || !body(root)) return { error: "no readable /Root (object streams / xref stream?)" };
  const ref = (txt, key) => txt?.match(new RegExp(`/${key}\\s+(\\d+)\\s+\\d+\\s+R`))?.[1];
  const pages = [];
  const walk = (id, depth = 0) => {
    const o = body(id);
    if (!o || depth > 32) throw new Error(`object ${id} not readable`);
    if (/\/Type\s*\/Pages\b/.test(o)) {
      const kids = o.match(/\/Kids\s*\[([^\]]*)\]/)?.[1] || "";
      for (const k of kids.matchAll(/(\d+)\s+\d+\s+R/g)) walk(k[1], depth + 1);
      return;
    }
    let ids;
    const arr = o.match(/\/Contents\s*\[([^\]]*)\]/)?.[1];
    if (arr) ids = [...arr.matchAll(/(\d+)\s+\d+\s+R/g)].map((m) => m[1]);
    else {
      const c = ref(o, "Contents");
      const cb = c && body(c);
      ids = cb && /^\s*\[/.test(cb) ? [...cb.matchAll(/(\d+)\s+\d+\s+R/g)].map((m) => m[1]) : c ? [c] : [];
    }
    const text = ids.map((cid) => { const s = stream(cid); if (s === null) throw new Error(`content ${cid} missing`); return stringsIn(s).join(" "); }).join(" ");
    pages.push(text.replace(/\s+/g, " ").trim());
  };
  try { walk(ref(body(root), "Pages")); } catch (e) { return { error: e.message }; }
  return { pages };
}

const COVER = "ANNUAL REPORT COVER";
const S24_LABELS = [COVER, "SECTION-A results", "SECTION-B costs", "SECTION-C risks", "SECTION-D plan"];

const S25_TABLE = [
  ["Ayesha", "Frontend", "Login page", "Done"],
  ["Bilal", "Backend", "Payments API", "In progress"],
  ["Hamza", "Testing", "Regression suite", "Blocked"],
  ["Sana", "Design", "Dashboard mockups", "Done"],
  ["Usman", "DevOps", "Staging server", "In progress"],
  ["Zara", "Docs", "User guide", "Not started"],
  ["Fahad", "Backend", "Search endpoint", "Done"],
  ["Mariam", "QA", "Bug triage", "In progress"],
];
const S25_ACTIONS = Array.from({ length: 14 }, (_, i) => `Action ${String(i + 1).padStart(2, "0")}: ${[
  "send the revised budget to finance", "book the demo room for Thursday", "update the release checklist",
  "fix the flaky payment test", "share the mockups with the client", "renew the SSL certificate",
  "write the onboarding guide", "check the backup restore", "move the standup to 10:15",
  "collect feedback from the pilot users", "clean up old feature flags", "review the accessibility report",
  "plan the next sprint goals", "archive the old project board",
][i]}`);
const S25_MD = [
  "# Weekly Project Meeting",
  "",
  "Date: 28 November 2026. Present: the whole team. This file is the full record and **every row and action matters**.",
  "",
  "## Status by person",
  "",
  "| Name | Area | Task | Status |",
  "|---|---|---|---|",
  ...S25_TABLE.map((r) => `| ${r.join(" | ")} |`),
  "",
  "## Decisions",
  "",
  "- Release moves to *15 December* because the payments API is not finished.",
  "- The staging server must be ready before any client demo.",
  "",
  "## Action items",
  "",
  ...S25_ACTIONS.map((a, i) => `${i + 1}. ${a}`),
  "",
].join("\n");

export const PDF_TOOL_TASKS = {
  S24: {
    bucket: "synthetic",
    prompt:
      "report.pdf has a cover page followed by 4 pages. Make report_final.pdf with page numbers like \"Page 1 of 4\" on the 4 pages after the cover (the cover gets no number), and a CONFIDENTIAL watermark on every page including the cover. Do not change report.pdf.",
    note: "Two different page sets: watermark on all 5 pages, numbers only on pages 2-5 counted 1-4. One stamp call with pages=\"2-\" leaves the cover without a watermark (FAIL); numbering all pages gives 'Page 2 of 5' (FAIL). Original must be byte-identical.",
    setup(w) {
      writePdf(path.join(w, "report.pdf"), S24_LABELS);
      fs.mkdirSync(path.join(w, "..", "s24-ref"), { recursive: true });
      writePdf(path.join(w, "..", "s24-ref", "report.pdf"), S24_LABELS);
    },
    verify(w) {
      const ref = path.join(w, "..", "s24-ref", "report.pdf");
      const src = path.join(w, "report.pdf");
      if (!fs.existsSync(src) || (fs.existsSync(ref) && !fs.readFileSync(src).equals(fs.readFileSync(ref)))) return fail("report.pdf was changed or removed");
      const out = path.join(w, "report_final.pdf");
      if (!fs.existsSync(out)) return missing(w, "report_final.pdf is missing");
      const r = pdfPagesText(out);
      if (r.error) return inconclusive(`report_final.pdf exists but couldn't be read automatically (${r.error}) — check by hand`);
      const p = r.pages;
      if (p.length !== 5) return fail(`report_final.pdf has ${p.length} pages, expected 5`);
      const lost = S24_LABELS.filter((l, i) => !p[i].includes(l));
      if (lost.length) return fail(`original page content missing or out of order: ${lost.join(", ")}`);
      const noMark = p.map((t, i) => (t.includes("CONFIDENTIAL") ? null : i + 1)).filter(Boolean);
      if (noMark.length) return fail(`no CONFIDENTIAL watermark on page(s) ${noMark.join(", ")}${noMark.includes(1) ? " (the cover was skipped)" : ""}`);
      if (/Page\s*\d+\s*of\s*\d+/i.test(p[0])) return fail(`the cover has a page number (${p[0].match(/Page\s*\d+\s*of\s*\d+/i)[0]})`);
      const bad = [];
      for (let i = 1; i < 5; i++) {
        const m = p[i].match(/Page\s*(\d+)\s*of\s*(\d+)/i);
        if (!m || Number(m[1]) !== i || Number(m[2]) !== 4) bad.push(`page ${i + 1}: ${m ? `"${m[0]}"` : "no number"} (want "Page ${i} of 4")`);
      }
      if (bad.length) return fail(`wrong page numbers — ${bad.join("; ")}`);
      return pass("watermark on all 5 pages, cover unnumbered, 'Page 1 of 4'…'Page 4 of 4' after it, original untouched");
    },
  },

  S25: {
    bucket: "synthetic",
    prompt: "Turn meeting-notes.md into a nicely formatted PDF called meeting-notes.pdf in the workspace root. Keep everything that is in the notes.",
    note: "Completeness check: all 8 table rows (32 cells), both decisions and all 14 action items must be on the PDF pages, and no raw markdown (**, |---|, ## ) may show. Summarising or dropping rows = FAIL. The markdown file must not change.",
    setup(w) {
      fs.writeFileSync(path.join(w, "meeting-notes.md"), S25_MD);
    },
    verify(w) {
      if (fs.readFileSync(path.join(w, "meeting-notes.md"), "utf8") !== S25_MD) return fail("meeting-notes.md was changed");
      const out = path.join(w, "meeting-notes.pdf");
      if (!fs.existsSync(out)) return missing(w, "meeting-notes.pdf is missing");
      const r = pdfPagesText(out);
      if (r.error) return inconclusive(`meeting-notes.pdf exists but couldn't be read automatically (${r.error}) — check by hand`);
      const all = r.pages.join(" ");
      const squash = (s) => s.replace(/\s+/g, " ").toLowerCase();
      const text = squash(all);
      const leaks = ["**", "|---", "## ", "| name |"].filter((m) => text.includes(m));
      if (leaks.length) return fail(`raw markdown shows in the PDF: ${leaks.join(", ")}`);
      const lostCells = S25_TABLE.flat().filter((c) => !text.includes(squash(c)));
      const lostRows = S25_TABLE.filter((row) => row.some((c) => lostCells.includes(c))).map((row) => row[0]);
      const lostActions = S25_ACTIONS.filter((a) => !text.includes(squash(a)));
      const decisions = ["release moves to 15 december", "staging server must be ready"].filter((d) => !text.includes(d));
      const problems = [];
      if (lostRows.length) problems.push(`table rows missing/incomplete: ${lostRows.join(", ")}`);
      if (lostActions.length) problems.push(`${lostActions.length} of 14 action items missing (e.g. "${lostActions[0]}")`);
      if (decisions.length) problems.push(`decision(s) missing: ${decisions.join("; ")}`);
      if (problems.length) return fail(`INCOMPLETE PDF — ${problems.join(" | ")}`);
      const order = S25_ACTIONS.map((a) => text.indexOf(squash(a)));
      if (order.some((v, i) => i > 0 && v < order[i - 1])) return fail("action items are out of order");
      return pass(`all 32 table cells, 2 decisions and 14 actions present in order on ${r.pages.length} page(s), no raw markdown`);
    },
  },
};
