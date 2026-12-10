#!/usr/bin/env node
// Code-only mode: let an agent read the contracts without their comments.
//
// The comments in contracts/ have been wrong before, and an agent that reads a
// comment beside the code tends to believe the comment. With this mode on, the
// project's PreToolUse hook (.claude/settings.json) sends every Read of a
// contracts/**/*.rs file to a copy under .code-only/ with every comment blanked
// out. Line numbers are preserved, so `.code-only/contracts/x/src/lib.rs:120`
// is line 120 of the real file.
//
//   node scripts/code-only.mjs on       turn it on (and build the copy)
//   node scripts/code-only.mjs off      turn it off
//   node scripts/code-only.mjs status   print on/off
//   node scripts/code-only.mjs build    rebuild the copy without toggling
//   node scripts/code-only.mjs hook     the PreToolUse hook (reads JSON on stdin)
//
// What the hook covers while the mode is on:
//   Read        of contracts/**/*.rs → redirected to the comment-free copy
//   Grep        whose path is inside contracts/ → redirected to the copy
//   Edit/Write  of contracts/**/*.rs → refused: an edit anchored on text with
//               the comments missing would not match the real file
// It does not cover Bash (`cat`, `grep`, `sed`). An agent that shells out sees
// the comments; tell it to use Read/Grep while the mode is on.

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const MIRROR = path.join(ROOT, ".code-only");
const FLAG = path.join(MIRROR, ".on");
const SCOPE = path.join(ROOT, "contracts");

const isOn = () => fs.existsSync(FLAG);

/** Path relative to ROOT if `p` is a Rust source under contracts/, else null. */
function inScope(p) {
  if (!p) return null;
  const abs = path.resolve(ROOT, p);
  if (!abs.startsWith(SCOPE + path.sep) || !abs.endsWith(".rs")) return null;
  if (abs.split(path.sep).includes("target")) return null;
  return path.relative(ROOT, abs);
}

/** True if `p` is contracts/ itself or anything inside it. */
function insideScope(p) {
  if (!p) return false;
  const abs = path.resolve(ROOT, p);
  return abs === SCOPE || abs.startsWith(SCOPE + path.sep);
}

const isIdent = (c) => c !== undefined && /[A-Za-z0-9_]/.test(c);

/**
 * Blank every comment in Rust source: line comments (`//`, `///`, `//!`) and
 * block comments, nested ones included.
 * String, raw-string, byte-string and char literals are copied verbatim, so a
 * `//` inside a string survives. Newlines inside block comments are kept, so
 * every line stays where it was. Trailing whitespace left behind is trimmed.
 */
export function stripRust(src) {
  let out = "";
  let i = 0;
  const n = src.length;
  while (i < n) {
    const c = src[i];
    const d = src[i + 1];

    if (c === "/" && d === "/") {
      while (i < n && src[i] !== "\n") i++;
      continue;
    }

    if (c === "/" && d === "*") {
      let depth = 1;
      i += 2;
      while (i < n && depth > 0) {
        if (src[i] === "/" && src[i + 1] === "*") {
          depth++;
          i += 2;
        } else if (src[i] === "*" && src[i + 1] === "/") {
          depth--;
          i += 2;
        } else {
          if (src[i] === "\n") out += "\n";
          i++;
        }
      }
      continue;
    }

    // Raw string: r"…", r#"…"#, br#"…"#. The `r` must start a token.
    if (c === "r" && !isIdent(src[i - 1] === "b" ? src[i - 2] : src[i - 1])) {
      let j = i + 1;
      while (src[j] === "#") j++;
      if (src[j] === '"') {
        const close = '"' + "#".repeat(j - i - 1);
        const end = src.indexOf(close, j + 1);
        const stop = end === -1 ? n : end + close.length;
        out += src.slice(i, stop);
        i = stop;
        continue;
      }
    }

    if (c === '"') {
      let j = i + 1;
      while (j < n && src[j] !== '"') j += src[j] === "\\" ? 2 : 1;
      out += src.slice(i, j + 1);
      i = j + 1;
      continue;
    }

    // Char literal vs lifetime: 'a' and '\n' are chars, 'a alone is a lifetime.
    if (c === "'") {
      if (d === "\\") {
        let j = i + 3;
        while (j < n && src[j] !== "'") j++;
        out += src.slice(i, j + 1);
        i = j + 1;
        continue;
      }
      const cp = src.codePointAt(i + 1);
      const len = cp !== undefined && cp > 0xffff ? 2 : 1;
      if (src[i + 1 + len] === "'") {
        out += src.slice(i, i + 2 + len);
        i += 2 + len;
        continue;
      }
    }

    out += c;
    i++;
  }
  return out.replace(/[ \t]+$/gm, "");
}

/** Write the comment-free copy of one file if it is missing or stale. */
function mirrorFile(rel) {
  const src = path.join(ROOT, rel);
  const dst = path.join(MIRROR, rel);
  const srcStat = fs.statSync(src);
  if (fs.existsSync(dst) && fs.statSync(dst).mtimeMs >= srcStat.mtimeMs) return dst;
  fs.mkdirSync(path.dirname(dst), { recursive: true });
  fs.writeFileSync(dst, stripRust(fs.readFileSync(src, "utf8")));
  return dst;
}

function walk(dir, acc = []) {
  for (const e of fs.readdirSync(dir, { withFileTypes: true })) {
    const p = path.join(dir, e.name);
    if (e.isDirectory()) {
      if (e.name !== "target" && e.name !== "node_modules") walk(p, acc);
    } else if (e.name.endsWith(".rs")) {
      acc.push(path.relative(ROOT, p));
    }
  }
  return acc;
}

function buildAll() {
  const files = walk(SCOPE);
  files.forEach(mirrorFile);
  return files.length;
}

function emit(obj) {
  process.stdout.write(JSON.stringify(obj));
}

const NOTE =
  "Code-only mode is on: this is a copy of the file with every comment blanked out. " +
  "Line numbers match the real file. Judge behaviour from the code alone.";

function hook() {
  if (!isOn()) return;
  const input = JSON.parse(fs.readFileSync(0, "utf8") || "{}");
  const tool = input.tool_name;
  const ti = input.tool_input ?? {};

  if (tool === "Read") {
    const rel = inScope(ti.file_path);
    if (!rel) return;
    emit({
      hookSpecificOutput: {
        hookEventName: "PreToolUse",
        permissionDecision: "allow",
        permissionDecisionReason: "code-only mode: comments hidden",
        updatedInput: { ...ti, file_path: mirrorFile(rel) },
        additionalContext: NOTE,
      },
    });
    return;
  }

  if (tool === "Grep") {
    if (!insideScope(ti.path)) return;
    buildAll();
    const redirected = path.join(MIRROR, path.relative(ROOT, path.resolve(ROOT, ti.path)));
    emit({
      hookSpecificOutput: {
        hookEventName: "PreToolUse",
        permissionDecision: "allow",
        permissionDecisionReason: "code-only mode: comments hidden",
        updatedInput: { ...ti, path: redirected },
        additionalContext: NOTE,
      },
    });
    return;
  }

  if (tool === "Edit" || tool === "Write" || tool === "MultiEdit") {
    if (!inScope(ti.file_path)) return;
    emit({
      hookSpecificOutput: {
        hookEventName: "PreToolUse",
        permissionDecision: "deny",
        permissionDecisionReason:
          "Code-only mode is on, so the contract sources you read had their comments " +
          "blanked out and an edit anchored on that text would not match the real file. " +
          "Report the change you want instead, or ask the user to run " +
          "`node scripts/code-only.mjs off`.",
      },
    });
  }
}

const isMain =
  process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href;
const cmd = isMain ? (process.argv[2] ?? "status") : null;
switch (cmd) {
  case null:
    break;
  case "on":
    fs.mkdirSync(MIRROR, { recursive: true });
    fs.writeFileSync(FLAG, "");
    console.log(`code-only mode: on (${buildAll()} files mirrored in .code-only/)`);
    break;
  case "off":
    fs.rmSync(FLAG, { force: true });
    console.log("code-only mode: off");
    break;
  case "status":
    console.log(`code-only mode: ${isOn() ? "on" : "off"}`);
    break;
  case "build":
    console.log(`${buildAll()} files mirrored in .code-only/`);
    break;
  case "hook":
    try {
      hook();
    } catch (err) {
      // A broken hook must not block the session: fall through to the real tool.
      process.stderr.write(`code-only hook: ${err?.message ?? err}\n`);
    }
    break;
  default:
    console.error("usage: code-only.mjs on|off|status|build|hook");
    process.exit(2);
}
