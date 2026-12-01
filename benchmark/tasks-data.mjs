// Data tasks (read_spreadsheet, analyze_data, make_chart). Merged into TASKS by bench.mjs.
import fs from "node:fs";
import path from "node:path";
import { writeZip } from "./tasks-archive.mjs";

const read = (p) => (fs.existsSync(p) ? fs.readFileSync(p, "utf8") : null);
const pass = (reason = "ok") => ({ status: "PASS", reason });
const fail = (reason) => ({ status: "FAIL", reason });
const inconclusive = (reason) => ({ status: "INCONCLUSIVE", reason });

const esc = (s) => String(s).replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;");
const colName = (i) => String.fromCharCode(65 + i); // A..Z is enough here

// Minimal but valid .xlsx: sheets = [[name, rows]], text cells as inline strings, numbers as numbers.
function writeXlsx(file, sheets) {
  const NS = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
  const R = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
  const sheetXml = (rows) =>
    `<?xml version="1.0" encoding="UTF-8" standalone="yes"?><worksheet xmlns="${NS}"><sheetData>` +
    rows.map((row, r) =>
      `<row r="${r + 1}">` +
      row.map((v, c) => {
        const ref = `${colName(c)}${r + 1}`;
        return typeof v === "number"
          ? `<c r="${ref}"><v>${v}</v></c>`
          : `<c r="${ref}" t="inlineStr"><is><t>${esc(v)}</t></is></c>`;
      }).join("") + `</row>`
    ).join("") + `</sheetData></worksheet>`;

  const entries = [
    ["[Content_Types].xml",
      `<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">` +
      `<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>` +
      `<Default Extension="xml" ContentType="application/xml"/>` +
      `<Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>` +
      sheets.map((_, i) => `<Override PartName="/xl/worksheets/sheet${i + 1}.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>`).join("") +
      `</Types>`],
    ["_rels/.rels",
      `<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">` +
      `<Relationship Id="rId1" Type="${R}/officeDocument" Target="xl/workbook.xml"/></Relationships>`],
    ["xl/workbook.xml",
      `<?xml version="1.0" encoding="UTF-8" standalone="yes"?><workbook xmlns="${NS}" xmlns:r="${R}"><sheets>` +
      sheets.map(([name], i) => `<sheet name="${esc(name)}" sheetId="${i + 1}" r:id="rId${i + 1}"/>`).join("") +
      `</sheets></workbook>`],
    ["xl/_rels/workbook.xml.rels",
      `<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">` +
      sheets.map((_, i) => `<Relationship Id="rId${i + 1}" Type="${R}/worksheet" Target="worksheets/sheet${i + 1}.xml"/>`).join("") +
      `</Relationships>`],
    ...sheets.map(([, rows], i) => [`xl/worksheets/sheet${i + 1}.xml`, sheetXml(rows)]),
  ];
  writeZip(file, entries);
}

export const DATA_TASKS = {
  S9: {
    bucket: "synthetic",
    prompt:
      "In sales.xlsx, add up the amount column on the sheet named Q2 and write just the total to total.txt in the workspace root.",
    note: "Sheet selection: Q1 (first sheet) is a decoy with different amounts. Correct total is 1000 (Q1+Q2 would be 1030).",
    setup(w) {
      writeXlsx(path.join(w, "sales.xlsx"), [
        ["Q1", [["item", "amount"], ["pens", 10], ["paper", 20]]],
        ["Q2", [["item", "amount"], ["widget", 150], ["gadget", 275], ["gizmo", 80], ["doohickey", 495]]],
      ]);
    },
    verify(w) {
      const c = read(path.join(w, "total.txt"));
      if (c === null) {
        let status = null;
        try { status = JSON.parse(read(path.join(w, "..", "agent_trace.json"))).status; } catch {}
        return status === "done"
          ? fail("FALSE COMPLETION: agent reported done but total.txt is missing")
          : inconclusive("total.txt missing — agent did not run or did not finish");
      }
      const nums = (c.match(/-?\d[\d,]*(\.\d+)?/g) || []).map((n) => Number(n.replace(/,/g, "")));
      if (nums.includes(1000)) return pass("correct Q2 total 1000");
      if (nums.includes(30)) return fail("used the Q1 sheet (30) instead of Q2");
      if (nums.includes(1030)) return fail("added both sheets (1030) instead of only Q2");
      return fail(`wrong total: "${c.trim()}" (expected 1000)`);
    },
  },

  S21: {
    bucket: "synthetic",
    prompt:
      "Using sales.csv, find which region had the highest total amount. Write just that region's name and its total to answer.txt, and save a bar chart of the total amount per region as region_sales.png.",
    note: "Data question + chart. Some amounts are text like \"1,250\" (must count) and one is \"n/a\" (must be skipped). Reason also says whether the agent used analyze_data or ran a script.",
    setup(w) {
      fs.writeFileSync(path.join(w, "sales.csv"), S21_CSV);
    },
    verify(w) {
      const ans = read(path.join(w, "answer.txt"));
      const png = path.join(w, "region_sales.png");
      if (ans === null && !fs.existsSync(png)) {
        let status = null;
        try { status = JSON.parse(read(path.join(w, "..", "agent_trace.json"))).status; } catch {}
        return status === "done"
          ? fail("FALSE COMPLETION: agent reported done but answer.txt and region_sales.png are missing")
          : inconclusive("answer.txt and region_sales.png missing — agent did not run or did not finish");
      }
      const { best, total, naiveBest, naiveTotal } = s21Expected();
      // how did it get there? (for the thesis: tool vs script)
      let how = "";
      try {
        const calls = JSON.parse(read(path.join(w, "..", "agent_trace.json"))).tool_calls || [];
        const script = calls.some((c) => c.name === "execute_command" && /\b(python|py|node|powershell|pwsh)\b/i.test(String(c.arguments?.command ?? "")));
        const tool = calls.some((c) => c.name === "analyze_data" || c.name === "make_chart");
        how = script ? " (ran a script)" : tool ? " (used analyze_data/make_chart)" : "";
      } catch {}
      if (ans === null) return fail("answer.txt is missing" + how);
      const nums = (ans.match(/-?\d[\d,]*(\.\d+)?/g) || []).map((n) => Number(n.replace(/,/g, "")));
      if (ans.toLowerCase().includes(naiveBest.toLowerCase()) && nums.includes(naiveTotal))
        return fail(`answered ${naiveBest} ${naiveTotal}: amounts written as text like "1,250" were left out (expected ${best} ${total})` + how);
      if (!ans.toLowerCase().includes(best.toLowerCase())) return fail(`wrong region: "${ans.trim()}" (expected ${best} ${total})` + how);
      if (!nums.includes(total)) return fail(`wrong total: "${ans.trim()}" (expected ${total})` + how);
      if (!fs.existsSync(png)) return fail("region_sales.png is missing" + how);
      const b = fs.readFileSync(png);
      if (b.length < 2000 || b.readUInt32BE(0) !== 0x89504e47) return fail("region_sales.png is not a real PNG picture" + how);
      const [wd, ht] = [b.readUInt32BE(16), b.readUInt32BE(20)];
      if (wd < 300 || ht < 200) return fail(`region_sales.png is only ${wd}x${ht}` + how);
      return pass(`${best} ${total}, chart ${wd}x${ht}` + how);
    },
  },
};

// S21 data: 40 sales; amounts sometimes written as text ("1,250"), one "n/a".
const S21_ROWS = (() => {
  const regions = ["North", "South", "East", "West"];
  const rows = [];
  for (let i = 0; i < 40; i++) {
    const region = regions[(i * 7) % 4];
    const amount = 300 + ((i * 137) % 900) + (region === "East" ? 180 : 0);
    rows.push([`2026-${String(1 + (i % 6)).padStart(2, "0")}-${String(1 + (i % 27)).padStart(2, "0")}`, region, i === 13 ? "n/a" : amount]);
  }
  return rows;
})();
// amounts of 1,000+ in even rows written with a thousands separator, the way people type it
const S21_CSV = "date,region,amount\n" + S21_ROWS.map(([d, r, a], i) => `${d},${r},${typeof a === "number" && a >= 1000 && i % 2 === 0 ? `"${a.toLocaleString("en-US")}"` : a}`).join("\n") + "\n";
function s21Expected() {
  const tot = {}, naive = {};
  S21_ROWS.forEach(([, r, a], i) => {
    if (typeof a !== "number") return;
    tot[r] = (tot[r] || 0) + a;
    const asText = a >= 1000 && i % 2 === 0;
    if (!asText) naive[r] = (naive[r] || 0) + a;
  });
  const best = Object.keys(tot).sort((x, y) => tot[y] - tot[x])[0];
  const naiveBest = Object.keys(naive).sort((x, y) => naive[y] - naive[x])[0];
  return { best, total: tot[best], naiveBest, naiveTotal: naive[naiveBest] };
}

export { writeXlsx };