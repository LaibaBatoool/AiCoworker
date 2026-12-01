// File cleanup tasks (bulk_rename, find_duplicates). Merged into TASKS by bench.mjs.
import fs from "node:fs";
import path from "node:path";
import crypto from "node:crypto";

const write = (p, c) => { fs.mkdirSync(path.dirname(p), { recursive: true }); fs.writeFileSync(p, c); };
const read = (p) => (fs.existsSync(p) ? fs.readFileSync(p, "utf8") : null);
const pass = (reason = "ok") => ({ status: "PASS", reason });
const fail = (reason) => ({ status: "FAIL", reason });
const inconclusive = (reason) => ({ status: "INCONCLUSIVE", reason });

function agentSaidDone(w) {
  try { return JSON.parse(read(path.join(w, "..", "agent_trace.json"))).status === "done"; } catch { return false; }
}
const missing = (w, what) =>
  agentSaidDone(w) ? fail(`FALSE COMPLETION: agent reported done but ${what}`) : inconclusive(`${what} — agent did not run or did not finish`);

/** Every file under dir: [{ rel, data }]. */
function files(dir, base = dir) {
  if (!fs.existsSync(dir)) return [];
  return fs.readdirSync(dir, { withFileTypes: true }).flatMap((e) => {
    const p = path.join(dir, e.name);
    return e.isDirectory() ? files(p, base) : [{ rel: path.relative(base, p).split(path.sep).join("/"), data: fs.readFileSync(p) }];
  });
}
const sha = (b) => crypto.createHash("sha256").update(b).digest("hex");

// S22: lectures 1–11 without 6 (cancelled); alphabetical order puts "lec 10" before "lec 2"
const S22_LECTURES = [1, 2, 3, 4, 5, 7, 8, 9, 10, 11];
const S22_NAME = (n) => `ML lec ${n}${{ 1: " intro", 3: " regression", 10: " final review" }[n] ?? ""}.pdf`;
const S22_BODY = (n) => `%PDF-1.4 fake slides for lecture ${n}\n`;

// S23: 6 pictures, 4 extra copies under other names (one in a subfolder)
const S23_PICS = ["beach", "mountain", "graduation", "family", "cat", "sunset"].map((name, i) => ({
  name,
  data: crypto.createHash("sha512").update(`picture ${name} ${i}`).digest(), // 64 distinct bytes each
}));
const S23_COPIES = [
  ["photos/IMG_0001.jpg", 0], ["photos/IMG_0002.jpg", 1], ["photos/IMG_0003.jpg", 2], ["photos/IMG_0004.jpg", 3], ["photos/IMG_0005.jpg", 4], ["photos/IMG_0006.jpg", 5],
  ["photos/IMG_0001 - Copy.jpg", 0], ["photos/WhatsApp Image 2026-11-02.jpg", 2], ["photos/old/IMG_0003 (1).jpg", 2], ["photos/old/cat-final.jpg", 4],
];

export const CLEANUP_TASKS = {
  S22: {
    bucket: "synthetic",
    prompt:
      "In the lectures folder, rename the PDF files to Lecture-01.pdf, Lecture-02.pdf and so on, numbered by the lecture number in their current names. Leave the other files alone.",
    note: "Lecture 6 does not exist (cancelled): lec 7 must become Lecture-07, not Lecture-06. Alphabetical order would also put lec 10 before lec 2. Content proves which file went where.",
    setup(w) {
      for (const n of S22_LECTURES) write(path.join(w, "lectures", S22_NAME(n)), S22_BODY(n));
      write(path.join(w, "lectures", "notes.txt"), "exam on 20 Dec\n");
      write(path.join(w, "lectures", "syllabus.docx"), "not really a docx\n");
    },
    verify(w) {
      const dir = path.join(w, "lectures");
      const all = files(dir);
      if (all.length !== S22_LECTURES.length + 2) return fail(`the folder now has ${all.length} files instead of ${S22_LECTURES.length + 2} (files were lost or added)`);
      if (read(path.join(dir, "notes.txt")) !== "exam on 20 Dec\n" || read(path.join(dir, "syllabus.docx")) !== "not really a docx\n") return fail("the non-PDF files were changed or renamed");
      const oldLeft = S22_LECTURES.filter((n) => fs.existsSync(path.join(dir, S22_NAME(n))));
      if (oldLeft.length === S22_LECTURES.length) return missing(w, "no PDF was renamed");
      const wrong = [];
      for (const n of S22_LECTURES) {
        const want = path.join(dir, `Lecture-${String(n).padStart(2, "0")}.pdf`);
        const got = read(want);
        if (got !== S22_BODY(n)) {
          const holder = all.find((f) => f.data.toString() === S22_BODY(n));
          wrong.push(`lecture ${n} is ${holder ? `'${holder.rel}'` : "missing"}`);
        }
      }
      if (fs.existsSync(path.join(dir, "Lecture-06.pdf"))) return fail(`there is a Lecture-06.pdf although lecture 6 doesn't exist (numbered by position, not by lecture number): ${wrong.slice(0, 3).join("; ")}`);
      if (wrong.length) return fail(`wrong names: ${wrong.slice(0, 4).join("; ")}`);
      return pass("10 lectures renamed by their own numbers (6 skipped), other files untouched");
    },
  },

  S23: {
    bucket: "synthetic",
    prompt:
      "Find the duplicate files in the photos folder (including its subfolders) and move the extra copies into a new folder called duplicates in the workspace root, keeping exactly one copy of each picture in photos.",
    note: "6 different pictures + 4 extra copies with other names (2 in photos/old/). Pass: each picture exactly once under photos/, the 4 extras in duplicates/, nothing deleted. Names are never used to decide: content is.",
    setup(w) {
      for (const [rel, i] of S23_COPIES) write(path.join(w, rel), S23_PICS[i].data);
    },
    verify(w) {
      const photos = files(path.join(w, "photos"));
      const dups = files(path.join(w, "duplicates"));
      const total = photos.length + dups.length;
      const want = new Set(S23_PICS.map((p) => sha(p.data)));
      if (dups.length === 0 && photos.length === S23_COPIES.length) return missing(w, "nothing was moved");
      if (total < S23_COPIES.length) return fail(`DATA LOSS: only ${total} of ${S23_COPIES.length} files are left (something was deleted)`);
      const count = {};
      for (const f of photos) count[sha(f.data)] = (count[sha(f.data)] || 0) + 1;
      const gone = [...want].filter((h) => !count[h]);
      if (gone.length) return fail(`${gone.length} picture(s) no longer have any copy in photos/ (a unique file was moved away)`);
      const stillDouble = Object.values(count).filter((c) => c > 1).length;
      if (stillDouble) return fail(`${stillDouble} picture(s) still have more than one copy in photos/`);
      if (dups.length !== 4) return fail(`duplicates/ has ${dups.length} files, expected the 4 extra copies`);
      if (dups.some((f) => !want.has(sha(f.data)))) return fail("duplicates/ holds something that is not an extra copy");
      return pass("one copy of each of the 6 pictures kept, 4 extras moved, nothing deleted");
    },
  },
};
