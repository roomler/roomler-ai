#!/usr/bin/env node
// instant-lint-audit.cjs — #4640: what clippy's `unchecked_time_subtraction` cannot hold by itself.
//
// WHY THIS EXISTS
//
//   `Instant::now() - d` panics on Windows while the host has been up for less than `d`, and never on
//   Linux or macOS, so no Linux lane and no Linux dev box trips on it (#1163, #4637). The root
//   Cargo.toml denies `clippy::unchecked_time_subtraction` for the whole workspace. That leaves four
//   gaps, and each is a rule here:
//
//   - A crate obeys [workspace.lints] only if its own manifest says `[lints] workspace = true`. One
//     that does not is linted by nothing, and no build says so.
//   - The lint matches std's `Instant`. `tokio::time::Instant - Duration` runs std's subtraction and
//     panics the same way, and clippy does not report it.
//   - The lint reads `a - b` alone. `t -= d` panics the same way on std's `Instant` too, and clippy
//     does not report it.
//   - An `#[allow]` of the lint without a reason says nothing to the next reader.
//
// WHAT IT READS
//
//   The root Cargo.toml, every manifest below agents/ and crates/ that the root does not exclude, and
//   every .rs file there except crates/vendored/. Comments and the text of string and char literals
//   are blanked first.
//
// WHAT IT REFUSES. A fault names the file, the line, the rule and the fix.
//
//   - lint level: the root Cargo.toml does not deny (or forbid) the lint.
//   - member:     a manifest with a [package] and without `[lints] workspace = true`.
//   - reason:     an `allow` or `expect` of the lint without a `reason`.
//   - tokio:      in shipped code, a tokio `Instant` with something taken off it that this script
//                 cannot see to be an `Instant` too: `t - d`, `t -= d`, `t + a - b`, `t.sub(d)`.
//                 `Instant - Instant` saturates at zero and passes.
//   - std:        in shipped code, `t -= d` or `t.sub_assign(d)` on std's `Instant`. `t - d` on it is
//                 clippy's.
//
//   An `Instant` is known by its text: `Instant::now()` and `Instant::from_std(..)` (for std's,
//   `.into_std()`) under any import or rename; a variable, a parameter or a closure's parameter declared with the type; a `let`
//   or a `Some(..)` taken from one; a field or a function of that type declared in any file. Test code
//   back-dates on purpose, so `#[cfg(test)]` items, the files behind a `#[cfg(test)] mod`, crates/tests
//   and the tests/, benches/ and examples/ folders are not read for these two rules.
//
//   What it cannot see: an `Instant` whose type is written nowhere near it (one that comes out of
//   a tuple, a loop or a generic function), and one made by another crate's macro. This is a text
//   check. Write `checked_sub`, `saturating_duration_since` or an addition on the other side, and it
//   has nothing to miss.
//
// USAGE
//   node scripts/instant-lint-audit.cjs              # audit this repository; exit 1 on a fault
//   node scripts/instant-lint-audit.cjs --selftest   # plant each fault and each sound form in a
//                                                    # throwaway tree; fail unless every fault is
//                                                    # caught and every sound form passes
//   node scripts/instant-lint-audit.cjs --root <dir> # audit another tree laid out the same way

'use strict';

const fs = require('fs');
const os = require('os');
const path = require('path');

const REPO = path.resolve(__dirname, '..');
const LINT = 'unchecked_time_subtraction';
const TOKIO = 'tokio::time::Instant';
const STD = 'std::time::Instant';

// `src` with every comment, and the text of every string and char literal, turned to spaces.
// Line ends stay, so an offset and a line number mean the same in both. (The lexer of
// scripts/scoped-default-audit.cjs.)
function blank(src) {
  const out = src.split('');
  const n = src.length;
  const wipe = (a, b) => {
    for (let k = a; k < b && k < n; k++) if (out[k] !== '\n' && out[k] !== '\r') out[k] = ' ';
  };
  const ident = (ch) => ch !== undefined && /[A-Za-z0-9_]/.test(ch);
  let i = 0;
  while (i < n) {
    const c = src[i];
    const d = src[i + 1];
    if (c === '/' && d === '/') {
      let j = i;
      while (j < n && src[j] !== '\n') j++;
      wipe(i, j);
      i = j;
      continue;
    }
    if (c === '/' && d === '*') {
      let depth = 1;
      let j = i + 2;
      while (j < n && depth > 0) {
        if (src[j] === '/' && src[j + 1] === '*') {
          depth++;
          j += 2;
        } else if (src[j] === '*' && src[j + 1] === '/') {
          depth--;
          j += 2;
        } else j++;
      }
      wipe(i, j);
      i = j;
      continue;
    }
    // A raw string, r"…" or r#"…"# (after a b or c too): no escapes; it ends at a quote followed by
    // as many hashes as it opened with.
    if ((c === 'r' || ((c === 'b' || c === 'c') && d === 'r')) && !ident(src[i - 1])) {
      const from = c === 'r' ? i + 1 : i + 2;
      let j = from;
      while (src[j] === '#') j++;
      if (src[j] === '"') {
        const close = `"${'#'.repeat(j - from)}`;
        const end = src.indexOf(close, j + 1);
        const stop = end < 0 ? n : end;
        wipe(j + 1, stop);
        i = end < 0 ? n : end + close.length;
        continue;
      }
    }
    if (c === '"') {
      let j = i + 1;
      while (j < n && src[j] !== '"') j += src[j] === '\\' ? 2 : 1;
      wipe(i + 1, j);
      i = j + 1;
      continue;
    }
    if (c === "'") {
      // A char literal: '\…' or one character (a surrogate pair is one). Anything else is a
      // lifetime or a label, which is code.
      if (d === '\\') {
        let j = i + 3;
        while (j < n && src[j] !== "'" && src[j] !== '\n') j++;
        wipe(i + 1, j);
        i = j + 1;
        continue;
      }
      if (d !== undefined && d !== '\n' && src[i + 2] === "'") {
        wipe(i + 1, i + 2);
        i += 3;
        continue;
      }
      const code = src.charCodeAt(i + 1);
      if (code >= 0xd800 && code <= 0xdbff && src[i + 3] === "'") {
        wipe(i + 1, i + 3);
        i += 4;
        continue;
      }
    }
    i++;
  }
  return out.join('');
}

const KEYWORDS = new Set(
  ('as async await box break const continue dyn else enum extern fn for if impl in let loop match mod move mut pub ' +
    'ref return static struct trait type unsafe use where while yield').split(' ')
);

// The blanked text as tokens: identifiers (a raw `r#name` as `name`), numbers and operators.
function tokens(t) {
  const out = [];
  const re =
    /(?:r#)?([A-Za-z_][A-Za-z0-9_]*)|(\d[A-Za-z0-9_]*(?:\.\d[A-Za-z0-9_]*)?)|(::|->|=>|==|!=|<=|>=|&&|\|\||\.\.=|\.\.|-=|\+=|\*=|\/=|\S)/g;
  let m;
  while ((m = re.exec(t))) {
    if (m[1] !== undefined) out.push({ k: 'id', v: m[1], o: m.index });
    else if (m[2] !== undefined) out.push({ k: 'num', v: m[2], o: m.index });
    else out.push({ k: 'p', v: m[3], o: m.index });
  }
  return out;
}

const isId = (x, v) => x !== undefined && x.k === 'id' && (v === undefined || x.v === v);
const isP = (x, v) => x !== undefined && x.k === 'p' && x.v === v;

// For each bracket, the index of the one that closes or opens it.
function pairs(tk) {
  const pair = new Array(tk.length).fill(-1);
  const stack = [];
  const close = { ')': '(', ']': '[', '}': '{' };
  tk.forEach((x, i) => {
    if (x.k !== 'p') return;
    if (x.v === '(' || x.v === '[' || x.v === '{') stack.push(i);
    else if (close[x.v]) {
      const from = stack.pop();
      if (from !== undefined && tk[from].v === close[x.v]) {
        pair[from] = i;
        pair[i] = from;
      }
    }
  });
  return pair;
}

// The names a file's `use` declarations bring in: name -> the full paths; and the globs.
function imports(tk) {
  const names = new Map();
  const globs = [];
  const add = (name, full) => {
    if (!names.has(name)) names.set(name, new Set());
    names.get(name).add(full);
  };
  for (let i = 0; i < tk.length; i++) {
    if (!isId(tk[i], 'use')) continue;
    let end = i + 1;
    while (end < tk.length && !isP(tk[end], ';')) end++;
    const tree = (j, prefix) => {
      if (isP(tk[j], '::')) j++;
      const segs = [...prefix];
      while (j < end) {
        if (isP(tk[j], '{')) {
          j++;
          while (j < end && !isP(tk[j], '}')) {
            j = tree(j, segs);
            if (isP(tk[j], ',')) j++;
          }
          return j + 1;
        }
        if (isP(tk[j], '*')) {
          globs.push(segs.join('::'));
          return j + 1;
        }
        if (tk[j].k !== 'id') return j + 1;
        if (isP(tk[j + 1], '::')) {
          segs.push(tk[j].v);
          j += 2;
          continue;
        }
        if (!isId(tk[j], 'self')) segs.push(tk[j].v);
        let name = segs[segs.length - 1];
        j++;
        if (isId(tk[j], 'as') && tk[j + 1]) {
          name = tk[j + 1].v;
          j += 2;
        }
        add(name, segs.join('::'));
        return j;
      }
      return j;
    };
    tree(i + 1, []);
    i = end;
  }
  return { names, globs };
}

// The file a `mod` of `rel` is in, without its `.rs`.
function moduleDir(rel) {
  const dir = path.posix.dirname(rel);
  const base = path.posix.basename(rel, '.rs');
  return ['mod', 'lib', 'main'].includes(base) ? dir : `${dir}/${base}`;
}

// Whether the tokens of a `cfg(..)` between `from` and `to` hold only in a test build.
function testOnly(tk, pair, from, to) {
  if (to === from + 1) return isId(tk[from], 'test');
  if (!isId(tk[from], 'all') || pair[from + 1] !== to - 1) return false;
  let start = from + 2;
  for (let i = start; i < to; i++) {
    if (isP(tk[i], '(')) i = pair[i] < 0 ? to : pair[i];
    else if (isP(tk[i], ',') || i === to - 1) {
      if (testOnly(tk, pair, start, i)) return true;
      start = i + 1;
    }
  }
  return false;
}

// Test code: a mark for each token of a `#[cfg(test)]` item, and the modules it declares.
function testCode(raw, rel, tk, pair) {
  const skip = new Array(tk.length).fill(false);
  const modules = [];
  let whole = false;
  for (let i = 0; i < tk.length; i++) {
    if (!isP(tk[i], '#')) continue;
    const inner = isP(tk[i + 1], '!');
    const open = i + (inner ? 2 : 1);
    if (!isP(tk[open], '[') || !isId(tk[open + 1], 'cfg') || pair[open] < 0) continue;
    if (!testOnly(tk, pair, open + 3, pair[open] - 1)) continue;
    if (inner) {
      if (i < 40) whole = true;
      continue;
    }
    // The attributes after it, then the item: to its `;`, its `,`, the end of its block, or the
    // bracket that closes what it stands in.
    let j = pair[open] + 1;
    let named = null;
    while (isP(tk[j], '#') && isP(tk[j + 1], '[') && pair[j + 1] > 0) {
      if (isId(tk[j + 2], 'path')) {
        const m = /"([^"]*)"/.exec(raw.slice(tk[j].o, tk[pair[j + 1]].o));
        if (m) named = m[1];
      }
      j = pair[j + 1] + 1;
    }
    let first = j;
    while (isId(tk[first], 'pub')) first = isP(tk[first + 1], '(') ? pair[first + 1] + 1 : first + 1;
    if (isId(tk[first], 'mod') && isP(tk[first + 2], ';')) {
      modules.push(
        named === null
          ? `${moduleDir(rel)}/${tk[first + 1].v}`
          : path.posix.join(path.posix.dirname(rel), named).replace(/\.rs$/, '')
      );
    }
    const block = ['fn', 'mod', 'impl', 'struct', 'enum', 'trait', 'unsafe', 'async', 'const', 'extern'];
    const statement = !(isId(tk[first]) && block.includes(tk[first].v)) || (isId(tk[first], 'const') && !isId(tk[first + 1], 'fn'));
    while (j < tk.length) {
      const x = tk[j];
      if (isP(x, '(') || isP(x, '[') || isP(x, '{')) {
        const end = pair[j] < 0 ? tk.length - 1 : pair[j];
        if (x.v === '{' && !statement) {
          j = end;
          break;
        }
        j = end + 1;
        continue;
      }
      if (isP(x, ';') || (isP(x, ',') && statement)) break;
      if (isP(x, ')') || isP(x, ']') || isP(x, '}')) {
        j--;
        break;
      }
      j++;
    }
    for (let k = i; k <= j && k < tk.length; k++) skip[k] = true;
    i = j;
  }
  return { skip, modules, whole };
}

// The names an Instant goes through and stays one, or an Option, a guard or a cell of one.
const KEEPS = new Set(
  ('unwrap expect unwrap_or unwrap_or_else unwrap_or_default clone as_ref as_mut copied cloned max min take lock ' +
    'borrow borrow_mut read write get insert get_or_insert get_or_insert_with replace or or_else ok last first ' +
    'front back iter checked_add checked_sub to_owned').split(' ')
);
// The methods that hand a closure what the receiver holds.
const HANDS_ON = new Set('map map_or map_or_else and_then is_some_and is_none_or filter inspect'.split(' '));

class Source {
  constructor(rel, raw) {
    this.rel = rel;
    this.text = blank(raw);
    this.tk = tokens(this.text);
    this.pair = pairs(this.tk);
    const t = testCode(raw, rel, this.tk, this.pair);
    this.testModules = t.modules;
    this.isTest = t.whole;
    this.code = t.skip.map((s) => !s);
    const { names, globs } = imports(this.tk.filter((_, i) => this.code[i]));
    this.names = names;
    this.globs = globs;
    this.parent = null;
    this.look(TOKIO);
  }

  // Which Instant the rest of this class looks for, with nothing found yet.
  look(clock) {
    this.clock = clock;
    this.vars = []; // { name, from, to }: such an Instant, and where the name holds
    this.fields = { yes: new Set(), no: new Set() };
    this.fns = { yes: new Set(), no: new Set() };
  }

  line(i) {
    return this.text.slice(0, this.tk[i].o).split('\n').length;
  }

  // The full paths `segs` may stand for in this file.
  resolve(segs) {
    const [head, ...rest] = segs;
    const own = this.names.get(head);
    let heads;
    if (own) heads = [...own];
    else {
      heads = [head];
      for (const g of this.globs) heads.push(`${g}::${head}`);
      if (this.parent && this.globs.some((g) => g === 'super' || g.startsWith('super::'))) {
        heads.push(...this.parent.resolve([head]));
      }
    }
    if (this.parent) {
      for (const h of [...heads]) if (/^super::[A-Za-z_0-9]+$/.test(h)) heads.push(...this.parent.resolve([h.slice(7)]));
    }
    return heads.map((h) => [h, ...rest].join('::').replace(/^::/, ''));
  }

  // The path that starts at token `i`: its segments and the token after it.
  pathAt(i) {
    const { tk } = this;
    if (isP(tk[i], '::')) i++;
    const segs = [];
    while (isId(tk[i])) {
      segs.push(tk[i].v);
      i++;
      if (!isP(tk[i], '::')) break;
      if (isP(tk[i + 1], '<')) {
        i = this.angle(i + 1) + 1;
        if (!isP(tk[i], '::')) break;
      }
      i++;
    }
    return { segs, end: i };
  }

  // The `>` that closes the `<` at `i`.
  angle(i) {
    let depth = 0;
    for (let j = i; j < this.tk.length; j++) {
      const x = this.tk[j];
      if (isP(x, '<')) depth++;
      else if (isP(x, '>') || isP(x, '>=')) {
        if (--depth === 0) return j;
      } else if ((isP(x, '(') || isP(x, '[')) && this.pair[j] > 0) j = this.pair[j];
      else if (isP(x, ';') || isP(x, '{')) return i;
    }
    return i;
  }

  // The end of the type that starts at `i`.
  typeEnd(i) {
    let j = i;
    while (j < this.tk.length) {
      const x = this.tk[j];
      if (isP(x, '<')) {
        const e = this.angle(j);
        if (e === j) return j;
        j = e;
      } else if ((isP(x, '(') || isP(x, '[')) && this.pair[j] > 0) j = this.pair[j];
      else if (x.k === 'p' && [',', ')', ';', '=', '{', '}', '>', '|', ']', '=>', '>='].includes(x.v)) return j;
      else if (isId(x, 'where')) return j;
      j++;
    }
    return j;
  }

  // Whether the type in [from, to) is such an Instant, or one behind an Option, a reference, a lock,
  // a list or a Result. A type of several parts (a tuple, a map) is not read.
  isInstantType(from, to) {
    for (let i = from; i < to; i++) {
      if (isP(this.tk[i], ',')) return false;
      if (isId(this.tk[i], 'fn') || isId(this.tk[i], 'dyn') || isId(this.tk[i], 'impl')) return false;
      if (!isId(this.tk[i]) || isP(this.tk[i - 1], '::')) continue;
      const { segs, end } = this.pathAt(i);
      if (this.resolve(segs).includes(this.clock)) return true;
      i = Math.max(i, end - 1);
    }
    return false;
  }

  // The declarations: fields and functions for every file, variables and parameters for this one.
  declare() {
    const { tk, pair, code } = this;
    this.bodies = []; // the functions, from `fn` to the end of the body
    for (let i = 0; i < tk.length; i++) {
      if (!code[i] || !isId(tk[i], 'fn') || !isId(tk[i + 1])) continue;
      let j = i + 2;
      if (isP(tk[j], '<')) j = this.angle(j) + 1;
      if (!isP(tk[j], '(') || pair[j] < 0) continue;
      j = pair[j] + 1;
      let returns = false;
      if (isP(tk[j], '->')) {
        const e = this.typeEnd(j + 1);
        returns = this.isInstantType(j + 1, e);
        j = e;
      }
      while (j < tk.length && !isP(tk[j], '{') && !isP(tk[j], ';')) j++;
      (returns ? this.fns.yes : this.fns.no).add(tk[i + 1].v);
      this.bodies.push([i, isP(tk[j], '{') && pair[j] > 0 ? pair[j] : j]);
    }
    for (let i = 1; i < tk.length; i++) {
      if (!code[i] || !isP(tk[i], ':') || !isId(tk[i - 1])) continue;
      const yes = this.isInstantType(i + 1, this.typeEnd(i + 1));
      const body = this.bodyOf(i);
      if (body) {
        if (yes) this.vars.push({ name: tk[i - 1].v, from: body[0], to: body[1] });
      } else (yes ? this.fields.yes : this.fields.no).add(tk[i - 1].v);
    }
  }

  // The innermost function around token `i`.
  bodyOf(i) {
    let best = null;
    for (const b of this.bodies) if (b[0] <= i && i <= b[1] && (!best || b[0] >= best[0])) best = b;
    return best;
  }

  // The `let`s, the `Some(..)`s and the closures' parameters taken from such an Instant.
  bind(all) {
    const { tk, pair, code } = this;
    this.all = all;
    for (let round = 0; round < 6; round++) {
      const before = this.vars.length;
      const put = (name, from, to) => {
        if (!this.vars.some((v) => v.name === name && v.from === from && v.to === to)) this.vars.push({ name, from, to });
      };
      for (let i = 0; i < tk.length; i++) {
        if (!code[i]) continue;
        if (isId(tk[i], 'let')) {
          let j = i + 1;
          let close = false;
          if ((isId(tk[j], 'Some') || isId(tk[j], 'Ok')) && isP(tk[j + 1], '(')) {
            j += 2;
            close = true;
          }
          while (isId(tk[j], 'mut') || isId(tk[j], 'ref') || isP(tk[j], '&')) j++;
          if (!isId(tk[j])) continue;
          const name = tk[j].v;
          j++;
          if (close) {
            if (!isP(tk[j], ')')) continue;
            j++;
          }
          if (!isP(tk[j], '=')) continue; // `: type` is read by declare()
          let end = j + 1;
          while (end < tk.length && !isP(tk[end], ';') && !isP(tk[end], '{') && !isId(tk[end], 'else') && !isP(tk[end], '&&')) {
            end = (isP(tk[end], '(') || isP(tk[end], '[')) && pair[end] > 0 ? pair[end] + 1 : end + 1;
          }
          const body = this.bodyOf(i);
          if (body && this.sum(j + 1, end)) put(name, body[0], body[1]);
        } else if (isP(tk[i], '.') && isId(tk[i + 1]) && HANDS_ON.has(tk[i + 1].v) && isP(tk[i + 2], '(') && pair[i + 2] > 0) {
          let j = i + 3;
          while (j < pair[i + 2] && !isP(tk[j], '|')) j++;
          j++;
          while (isP(tk[j], '&') || isId(tk[j], 'mut')) j++;
          if (isId(tk[j]) && isP(tk[j + 1], '|') && this.operand(this.operandStart(i), i)) {
            put(tk[j].v, i + 2, pair[i + 2]);
          }
        }
      }
      if (this.vars.length === before) return;
    }
  }

  // `name` as a field, a method or a function: this file's own declaration decides, then any file's.
  known(kind, name) {
    if (kind === 'fns' && name === 'into_std') return this.clock === STD;
    if (this[kind].yes.has(name)) return true;
    if (this[kind].no.has(name)) return false;
    return this.all[kind].has(name);
  }

  // Whether [from, to) is a sum that is such an Instant: its first part is one, and no later part
  // takes another one off it.
  sum(from, to) {
    const { tk, pair } = this;
    const parts = [];
    let start = from;
    let sign = '+';
    for (let i = from; i < to; i++) {
      const x = tk[i];
      if ((isP(x, '(') || isP(x, '[') || isP(x, '{')) && pair[i] > 0) i = pair[i];
      else if ((isP(x, '+') || isP(x, '-')) && i > start && endsOperand(tk[i - 1])) {
        parts.push([sign, start, i]);
        sign = x.v;
        start = i + 1;
      }
    }
    parts.push([sign, start, to]);
    if (!this.operand(parts[0][1], parts[0][2])) return false;
    return !parts.slice(1).some(([s, a, b]) => s === '-' && this.operand(a, b));
  }

  // Whether [from, to) is one operand that is such an Instant (or an Option, a guard, a list of one).
  operand(from, to) {
    const { tk, pair } = this;
    let i = from;
    while (isP(tk[i], '&') || isP(tk[i], '*') || isP(tk[i], '&&') || isId(tk[i], 'mut')) i++;
    if (i >= to) return false;
    let is = false;
    if (isP(tk[i], '(')) {
      if (pair[i] < 0) return false;
      is = this.sum(i + 1, pair[i]);
      i = pair[i] + 1;
    } else if (isId(tk[i]) || isP(tk[i], '::')) {
      const { segs, end } = this.pathAt(i);
      if (!segs.length) return false;
      const last = segs[segs.length - 1];
      if (isP(tk[end], '(')) {
        if (pair[end] < 0) return false;
        const full = this.resolve(segs);
        if (full.includes(`${this.clock}::now`) || full.includes(`${this.clock}::from_std`)) is = true;
        else if (segs.length === 1 && (last === 'Some' || last === 'Ok')) is = this.sum(end + 1, pair[end]);
        // `Instant::now()` of another type is not ours, whatever a method `now` returns.
        else is = !(segs.length > 1 && last === 'now') && this.known('fns', last);
        i = pair[end] + 1;
      } else {
        is = segs.length === 1 && this.vars.some((v) => v.name === last && v.from <= i && i <= v.to);
        i = end;
      }
    } else return false;
    while (i < to) {
      if (isP(tk[i], '?')) i++;
      else if (isP(tk[i], '[') && pair[i] > 0) i = pair[i] + 1;
      else if (isP(tk[i], '.') && isId(tk[i + 1], 'await')) i += 2;
      else if (isP(tk[i], '.') && isId(tk[i + 1])) {
        const name = tk[i + 1].v;
        let j = i + 2;
        if (isP(tk[j], '::') && isP(tk[j + 1], '<')) j = this.angle(j + 1) + 1;
        if (isP(tk[j], '(')) {
          if (pair[j] < 0) return false;
          is = (is && KEEPS.has(name)) || (!KEEPS.has(name) && this.known('fns', name));
          i = pair[j] + 1;
        } else {
          is = this.known('fields', name);
          i = j;
        }
      } else return false;
    }
    return is;
  }

  // Where the operand that ends before token `end` starts.
  operandStart(end) {
    const { tk, pair } = this;
    let j = end - 1;
    for (;;) {
      if (isP(tk[j], '?')) {
        j--;
        continue;
      }
      if (isP(tk[j], ')') || isP(tk[j], ']')) {
        if (pair[j] < 0) return j;
        j = pair[j];
        const p = tk[j - 1];
        if (isP(p, '>')) {
          // a turbofish, `name::<T>(..)`
          let k = j - 1;
          let depth = 0;
          for (; k > 0; k--) {
            if (isP(tk[k], '>')) depth++;
            else if (isP(tk[k], '<') && --depth === 0) break;
          }
          if (isP(tk[k - 1], '::')) {
            j = k - 2;
            continue;
          }
        }
        if ((isId(p) && !KEYWORDS.has(p.v)) || isP(p, ')') || isP(p, ']') || isP(p, '?')) {
          j--;
          continue;
        }
      } else if (isP(tk[j - 1], '.') || isP(tk[j - 1], '::')) {
        if (j < 2) return j;
        j -= 2;
        continue;
      }
      while ((isP(tk[j - 1], '*') || isP(tk[j - 1], '&')) && !endsOperand(tk[j - 2])) j--;
      return j;
    }
  }

  // Where the sum that ends before the operator at `end` starts.
  sumStart(end) {
    let j = this.operandStart(end);
    while (j > 1 && this.tk[j - 1].k === 'p' && '+-*/%'.includes(this.tk[j - 1].v) && endsOperand(this.tk[j - 2])) {
      j = this.operandStart(j - 1);
    }
    return j;
  }

  // Where the operand that starts at `i` ends.
  operandEnd(i) {
    const { tk, pair } = this;
    while (isP(tk[i], '&') || isP(tk[i], '*') || isP(tk[i], '-') || isP(tk[i], '&&')) i++;
    if (isP(tk[i], '(')) i = pair[i] < 0 ? i + 1 : pair[i] + 1;
    else if (isId(tk[i]) || isP(tk[i], '::')) i = this.pathAt(i).end;
    else return i + 1;
    for (;;) {
      if ((isP(tk[i], '(') || isP(tk[i], '[')) && pair[i] > 0) i = pair[i] + 1;
      else if (isP(tk[i], '?')) i++;
      else if (isP(tk[i], '.')) i = isP(tk[i + 2], '::') && isP(tk[i + 3], '<') ? this.angle(i + 3) + 1 : i + 2;
      else return i;
    }
  }

  // The subtractions of the shipped code: { at, form }. For std's Instant only the forms clippy does
  // not read: `-=` and `sub_assign`.
  subtractions() {
    const { tk, pair, code } = this;
    const std = this.clock === STD;
    const out = [];
    const text = (a, b) => this.text.slice(tk[a].o, b < tk.length ? tk[b].o : undefined).replace(/\s+/g, ' ').trim().slice(0, 120);
    for (let i = 1; i < tk.length; i++) {
      if (!code[i]) continue;
      if (((isP(tk[i], '-') && !std) || isP(tk[i], '-=')) && endsOperand(tk[i - 1])) {
        const from = this.sumStart(i);
        if (!this.sum(from, i)) continue;
        const to = this.operandEnd(i + 1);
        const scaled = tk[to] && tk[to].k === 'p' && '*/%'.includes(tk[to].v);
        if (tk[i].v === '-' && !scaled && this.operand(i + 1, to)) continue;
        out.push({ at: i, form: text(from, to) });
      } else if (isId(tk[i]) && (std ? /^sub_assign$/ : /^sub(_assign)?$/).test(tk[i].v) && isP(tk[i + 1], '(') && pair[i + 1] > 0) {
        if (isP(tk[i - 1], '.')) {
          const from = this.operandStart(i - 1);
          if (this.operand(from, i - 1) && !this.sum(i + 2, pair[i + 1])) out.push({ at: i, form: text(from, pair[i + 1] + 1) });
        } else if (isP(tk[i - 1], '::')) {
          let comma = i + 2;
          while (comma < pair[i + 1] && !isP(tk[comma], ',')) comma = isP(tk[comma], '(') && pair[comma] > 0 ? pair[comma] + 1 : comma + 1;
          if (this.sum(i + 2, comma) && !this.sum(comma + 1, pair[i + 1])) {
            out.push({ at: i, form: text(this.operandStart(i + 1), pair[i + 1] + 1) });
          }
        }
      }
    }
    return out;
  }

  // The `allow`s and `expect`s of the lint that give no reason, in test code too.
  unreasoned() {
    const { tk, pair } = this;
    const out = [];
    for (let i = 0; i < tk.length; i++) {
      if (!isId(tk[i], 'allow') && !isId(tk[i], 'expect')) continue;
      if (!isP(tk[i + 1], '(') || pair[i + 1] < 0) continue;
      const args = tk.slice(i + 2, pair[i + 1]);
      if (args.some((x) => isId(x, LINT)) && !args.some((x) => isId(x, 'reason'))) out.push(i);
    }
    return out;
  }
}

const endsOperand = (x) =>
  x !== undefined && (x.k === 'num' || (x.k === 'id' && !KEYWORDS.has(x.v)) || isP(x, ')') || isP(x, ']') || isP(x, '?') || isId(x, 'await'));

// A manifest's tables: `[name]` -> its lines without comments, and '' for what stands above the first.
function tables(text) {
  const out = new Map([['', []]]);
  let at = '';
  for (const raw of text.split(/\r?\n/)) {
    const line = raw.replace(/^((?:[^#"']|"[^"]*"|'[^']*')*)#.*$/, '$1').trim();
    const head = /^\[([^[\]]+)\]$/.exec(line);
    if (head) {
      at = head[1].replace(/\s/g, '');
      if (!out.has(at)) out.set(at, []);
    } else if (/^\[\[/.test(line)) {
      at = line;
      if (!out.has(at)) out.set(at, []);
    } else if (line) out.get(at).push(line);
  }
  return out;
}

const list = (lines, key) => {
  const m = new RegExp(`(?:^|\\n)${key}\\s*=\\s*\\[([^\\]]*)\\]`).exec((lines || []).join('\n'));
  return m ? [...m[1].matchAll(/["']([^"']*)["']/g)].map((x) => x[1]) : [];
};

const optsIn = (t) =>
  (t.get('lints') || []).some((l) => /^workspace\s*=\s*true$/.test(l)) ||
  (t.get('') || []).some((l) => /^lints(\.workspace\s*=\s*true|\s*=\s*\{\s*workspace\s*=\s*true\s*,?\s*\})$/.test(l));

function audit(root) {
  const faults = [];
  const read = (rel) => fs.readFileSync(path.join(root, rel), 'utf8');
  const top = tables(read('Cargo.toml'));
  const workspace = top.get('workspace');
  const exclude = list(workspace, 'exclude');

  const level = (top.get('workspace.lints.clippy') || []).find((l) => l.startsWith(LINT)) || '';
  if (!new RegExp(`^${LINT}\\s*=\\s*("deny"|\\{.*level\\s*=\\s*"deny".*\\})$`).test(level)) {
    faults.push(
      `Cargo.toml:1: lint level: [workspace.lints.clippy] does not say ${LINT} = "deny"; ` +
        'without it a back-dated Instant that panics on Windows passes every lane'
    );
  }

  const manifests = new Set(list(workspace, 'members').map((m) => `${m}/Cargo.toml`));
  const files = [];
  const walk = (rel) => {
    if (exclude.includes(rel) || !fs.existsSync(path.join(root, rel))) return;
    for (const e of fs.readdirSync(path.join(root, rel), { withFileTypes: true })) {
      if (e.isDirectory()) {
        if (e.name !== 'target' && e.name !== 'node_modules' && !e.name.startsWith('.')) walk(`${rel}/${e.name}`);
      } else if (e.name === 'Cargo.toml') manifests.add(`${rel}/${e.name}`);
      else if (e.name.endsWith('.rs')) files.push(`${rel}/${e.name}`);
    }
  };
  walk('agents');
  walk('crates');
  files.sort();

  for (const m of [...manifests].sort()) {
    if (m.includes('*')) {
      faults.push(`Cargo.toml:1: member: the member "${m}" is a pattern, which this script does not expand; name each crate`);
      continue;
    }
    const t = tables(read(m));
    if (t.has('package') && !optsIn(t)) {
      faults.push(`${m}:1: member: no [lints] table with workspace = true, so no lane lints this crate for ${LINT}; add the two lines`);
    }
  }

  const all = files.map((f) => new Source(f, read(f)));
  const byRel = new Map(all.map((s) => [s.rel, s]));
  const testFile = new Set();
  const testDir = [];
  for (const s of all) {
    if (s.isTest) testFile.add(s.rel);
    for (const m of s.testModules) {
      testFile.add(`${m}.rs`);
      testDir.push(`${m}/`);
    }
    // The module a file is declared in: a.rs or a/mod.rs for a/b.rs.
    const dir = path.posix.dirname(s.rel);
    const base = path.posix.basename(s.rel);
    const home = base === 'mod.rs' ? path.posix.dirname(dir) : dir;
    s.parent = [`${home}.rs`, `${home}/mod.rs`, `${home}/lib.rs`, `${home}/main.rs`]
      .filter((p) => p !== s.rel)
      .map((p) => byRel.get(p))
      .find(Boolean) || null;
  }
  const isTest = (rel) =>
    testFile.has(rel) || testDir.some((d) => rel.startsWith(d)) || rel.startsWith('crates/tests/') || /\/(tests|benches|examples)\//.test(rel);

  const shipped = all.filter((s) => !isTest(s.rel));
  const naming = {};
  for (const [rule, clock, whose] of [
    ['tokio', TOKIO, "a tokio Instant, which panics on Windows soon after a boot, and clippy does not see it"],
    ['std', STD, "std's Instant, which panics on Windows soon after a boot, and clippy reads `a - b` alone"],
  ]) {
    for (const s of shipped) {
      s.look(clock);
      s.declare();
    }
    const known = { fields: new Set(), fns: new Set() };
    for (const s of shipped) {
      for (const f of s.fields.yes) known.fields.add(f);
      for (const f of s.fns.yes) known.fns.add(f);
    }
    naming[rule] = 0;
    for (const s of shipped) {
      s.bind(known);
      if (s.vars.length || s.fields.yes.size || s.fns.yes.size) naming[rule]++;
      for (const { at, form } of s.subtractions()) {
        faults.push(`${s.rel}:${s.line(at)}: ${rule}: \`${form}\` takes a Duration off ${whose}; use checked_sub, or compare the other way round`);
      }
    }
  }
  for (const s of all) {
    for (const at of s.unreasoned()) {
      faults.push(`${s.rel}:${s.line(at)}: reason: this attribute turns ${LINT} off without a reason = "..."; say what keeps the subtraction from going below zero`);
    }
  }
  return { faults, seen: { manifests: manifests.size, files: shipped.length, naming } };
}

// A throwaway tree: one crate that obeys the workspace's lints, and what a cell puts in place of it.
const ROOT_OK = `[workspace]\nmembers = [\n    "crates/a", # the one crate\n]\nexclude = ["crates/vendored/b"]\n\n[workspace.lints.clippy]\n${LINT} = "deny"\n`;
const CRATE_OK = '[package]\nname = "a"\n\n[lints]\nworkspace = true\n';
const USE = 'use tokio::time::Instant;\n';
const lib = (text) => ({ 'crates/a/src/lib.rs': text });
const ATTR = `clippy::${LINT}`;

const CELLS = [
  // The lint and the manifests.
  { name: 'the root denies the lint and the crate opts in', files: {} },
  { name: 'the root does not name the lint', rule: 'lint level', files: { 'Cargo.toml': ROOT_OK.replace(/\n\[workspace\.lints[^]*$/, '\n') } },
  { name: 'the root only warns', rule: 'lint level', files: { 'Cargo.toml': ROOT_OK.replace('"deny"', '"warn"') } },
  { name: 'the lint is commented out', rule: 'lint level', files: { 'Cargo.toml': ROOT_OK.replace(LINT, `# ${LINT}`) } },
  { name: 'a member without [lints]', rule: 'member', files: { 'crates/a/Cargo.toml': '[package]\nname = "a"\n' } },
  { name: 'a member with lints of its own', rule: 'member', files: { 'crates/a/Cargo.toml': '[package]\nname = "a"\n\n[lints.rust]\nunused = "deny"\n' } },
  { name: 'a member whose opt-in is commented out', rule: 'member', files: { 'crates/a/Cargo.toml': '[package]\nname = "a"\n\n[lints]\n# workspace = true\n' } },
  { name: 'workspace = true in another table', rule: 'member', files: { 'crates/a/Cargo.toml': '[package]\nname = "a"\n\n[dependencies.serde]\nworkspace = true\n' } },
  { name: 'a crate the members do not list', rule: 'member', files: { 'agents/new/Cargo.toml': '[package]\nname = "new"\n' } },
  { name: 'an excluded crate', files: { 'crates/vendored/b/Cargo.toml': '[package]\nname = "b"\n', 'crates/vendored/b/src/lib.rs': `${USE}fn f() { let a = Instant::now() - D; }\n` } },

  // Attributes.
  { name: 'an allow without a reason', rule: 'reason', files: lib(`#[allow(${ATTR})]\nfn f() {}\n`) },
  { name: 'an expect without a reason, in a test build', rule: 'reason', files: lib(`#![cfg_attr(test, expect(${ATTR}))]\n`) },
  { name: 'an allow with its reason', files: lib(`#[allow(${ATTR}, reason = "a < b above")]\nfn f() {}\n`) },

  // tokio's Instant, refused.
  { name: 'Instant::now() - d', rule: 'tokio', files: lib(`${USE}fn f(d: Duration) { let a = Instant::now() - d; }\n`) },
  { name: 'the full path', rule: 'tokio', files: lib('fn f(d: Duration) { let a = tokio::time::Instant::now() - d; }\n') },
  { name: 'through the module', rule: 'tokio', files: lib('use tokio::{sync::mpsc, time};\nfn f(d: Duration) { let a = time::Instant::now() - d; }\n') },
  { name: 'under another name', rule: 'tokio', files: lib('use tokio::time::{sleep, Instant as TokioInstant};\nfn f() { let a = TokioInstant::now() - Duration::from_secs(120); }\n') },
  { name: 'through a glob', rule: 'tokio', files: lib('use tokio::time::*;\nfn f(d: Duration) { let a = Instant::now() - d; }\n') },
  { name: 'a parameter', rule: 'tokio', files: lib(`${USE}fn f(now: Instant, d: Duration) -> bool { g(now - d) }\n`) },
  { name: 'a let, over two lines', rule: 'tokio', files: lib(`${USE}fn f() {\n    let now = Instant::now();\n    let old = now\n        - Duration::from_secs(120);\n}\n`) },
  { name: 'a Some(..) of an Option', rule: 'tokio', files: lib(`${USE}fn f(at: Option<Instant>, d: Duration) { if let Some(t) = at { g(t - d); } }\n`) },
  { name: "a closure's parameter", rule: 'tokio', files: lib(`${USE}fn f(at: Option<Instant>, d: Duration) { let a = at.map(|t| t - d); }\n`) },
  { name: 'a field, in another file', rule: 'tokio', files: { 'crates/a/src/lib.rs': `mod b;\n${USE}pub struct S { pub due: Instant }\n`, 'crates/a/src/b.rs': 'fn f(s: &super::S, d: Duration) { g(s.due - d); }\n' } },
  { name: "a function's result", rule: 'tokio', files: lib(`${USE}fn gate() -> Instant { Instant::now() }\nfn f(d: Duration) { g(gate() - d); }\n`) },
  { name: "the parent module's import", rule: 'tokio', files: { 'crates/a/src/lib.rs': `mod b;\n${USE}`, 'crates/a/src/b.rs': 'use super::*;\nfn f(d: Duration) { g(Instant::now() - d); }\n' } },
  { name: 't + a - b', rule: 'tokio', files: lib(`${USE}fn f(t: Instant, a: Duration, b: Duration) { g(t + a - b); }\n`) },
  { name: '(t + a) - b', rule: 'tokio', files: lib(`${USE}fn f(t: Instant, a: Duration, b: Duration) { g((t + a) - b); }\n`) },
  { name: 't - 2 * d', rule: 'tokio', files: lib(`${USE}fn f(t: Instant, d: Duration) { g(t - d * 2); }\n`) },
  { name: 't -= d', rule: 'tokio', files: lib(`${USE}fn f(mut t: Instant, d: Duration) { t -= d; }\n`) },
  { name: 't.sub(d)', rule: 'tokio', files: lib(`${USE}fn f(t: Instant, d: Duration) { g(t.sub(d)); }\n`) },
  { name: 'Sub::sub(t, d)', rule: 'tokio', files: lib(`${USE}fn f(t: Instant, d: Duration) { g(std::ops::Sub::sub(t, d)); }\n`) },
  { name: 'Windows code', rule: 'tokio', files: lib(`${USE}#[cfg(windows)]\nfn f(t: Instant, d: Duration) { g(t - d); }\n`) },
  { name: 'code of a build that is a test or not', rule: 'tokio', files: lib(`${USE}#[cfg(any(test, windows))]\nfn f(t: Instant, d: Duration) { g(t - d); }\n`) },
  { name: 'code after a test module', rule: 'tokio', files: lib(`${USE}#[cfg(test)]\nmod tests { fn g() {} }\nfn f(t: Instant, d: Duration) { g(t - d); }\n`) },

  // std's Instant, the forms clippy does not read.
  { name: "std's t -= d", rule: 'std', files: lib('use std::time::Instant;\nfn f(mut t: Instant, d: Duration) { t -= d; }\n') },
  { name: "std's t -= d, of a let", rule: 'std', files: lib('use std::time::{Duration, Instant};\nfn f() {\n    let mut t = Instant::now();\n    t -= Duration::from_secs(120);\n}\n') },
  { name: "std's t -= d, of a field", rule: 'std', files: lib('pub struct S { due: std::time::Instant }\nimpl S { fn f(&mut self, d: Duration) { self.due -= d; } }\n') },
  { name: "std's t -= d, out of tokio's", rule: 'std', files: lib(`${USE}fn f(at: Instant, d: Duration) { let mut t = at.into_std(); t -= d; }\n`) },
  { name: "std's t.sub_assign(d)", rule: 'std', files: lib('use std::time::Instant;\nfn f(mut t: Instant, d: Duration) { t.sub_assign(d); }\n') },

  // tokio's Instant, sound.
  { name: 'checked_sub', files: lib(`${USE}fn f(d: Duration) { let a = Instant::now().checked_sub(d); }\n`) },
  { name: 'Instant - Instant', files: lib(`${USE}fn f(due: Instant) { let now = Instant::now(); let left = due - now; g(due - Instant::now()); g(left - D); }\n`) },
  { name: 'Instant + Duration', files: lib(`${USE}fn f(d: Duration) { let a = Instant::now() + d; }\n`) },
  { name: 'a number of the same name in another function', files: lib(`${USE}fn f(at: Instant) { g(at); }\nfn h(at: u64) -> u64 { at - 1 }\n`) },
  { name: "std's Instant, which clippy reads", files: lib('use std::time::Instant;\nfn f(d: Duration) { let a = Instant::now() - d; }\n') },
  { name: "std's t - d in a let, which clippy reads", files: lib('use std::time::Instant;\nfn f(mut t: Instant, d: Duration) { let a = t - d; t = a; }\n') },
  { name: 'Duration -= Duration', files: lib('use std::time::{Duration, Instant};\nfn f(t: Instant, mut left: Duration) { left -= t.elapsed(); }\n') },
  { name: "std's t += d", files: lib('use std::time::Instant;\nfn f(mut t: Instant, d: Duration) { t += d; }\n') },
  { name: "std's t -= d in a test module", files: lib('use std::time::Instant;\n#[cfg(test)]\nmod tests { use super::*; fn f(mut t: Instant, d: Duration) { t -= d; } }\n') },
  { name: 'a comment and a string', files: lib(`${USE}// Instant::now() - d\nfn f() { g("Instant::now() - d"); }\n`) },
  { name: 'a negative number and an arrow', files: lib(`${USE}fn f(at: Instant) -> i64 { g(at, -1) }\n`) },
  { name: 'a test module', files: lib(`${USE}#[cfg(test)]\nmod tests { fn f(d: Duration) { let a = Instant::now() - d; } }\n`) },
  { name: 'a test module in a file of its own', files: { 'crates/a/src/lib.rs': '#[cfg(all(test, windows))]\nmod cells;\n', 'crates/a/src/cells.rs': `${USE}fn f(d: Duration) { let a = Instant::now() - d; }\n` } },
  { name: 'an integration test', files: { 'crates/a/tests/t.rs': `${USE}fn f(d: Duration) { let a = Instant::now() - d; }\n` } },
];

function selftest() {
  let wrong = 0;
  for (const cell of CELLS) {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'instant-lint-audit-'));
    try {
      const files = { 'Cargo.toml': ROOT_OK, 'crates/a/Cargo.toml': CRATE_OK, 'crates/a/src/lib.rs': '', ...cell.files };
      for (const [rel, text] of Object.entries(files)) {
        fs.mkdirSync(path.dirname(path.join(root, rel)), { recursive: true });
        fs.writeFileSync(path.join(root, rel), text);
      }
      const { faults } = audit(root);
      const right = cell.rule ? faults.length === 1 && faults[0].includes(`: ${cell.rule}: `) : faults.length === 0;
      if (right) console.log(`${cell.rule ? 'caught' : 'passes'}   ${cell.name}${cell.rule ? `\n         ${faults[0]}` : ''}`);
      else {
        wrong++;
        console.log(`WRONG    ${cell.name}: expected ${cell.rule ? `one "${cell.rule}" fault` : 'no fault'}, read ${faults.length}`);
        for (const f of faults) console.log(`         ${f}`);
      }
    } finally {
      fs.rmSync(root, { recursive: true, force: true });
    }
  }
  console.log(`instant-lint-audit selftest: ${wrong === 0 ? `all ${CELLS.length} cells as expected` : `${wrong} of ${CELLS.length} cells wrong`}`);
  return wrong === 0 ? 0 : 1;
}

function main(argv) {
  if (argv[0] === '--selftest' && argv.length === 1) return selftest();
  let root = REPO;
  if (argv[0] === '--root' && argv[1] && argv.length === 2) root = path.resolve(argv[1]);
  else if (argv.length) {
    console.error('usage: node scripts/instant-lint-audit.cjs [--selftest | --root <dir>]');
    return 2;
  }
  const { faults, seen } = audit(root);
  for (const f of faults) console.log(f);
  console.log(
    `instant-lint-audit: ${seen.manifests} manifests, ${seen.files} shipped sources, ${seen.naming.tokio} of them holding a tokio Instant and ${seen.naming.std} std's; ` +
      `${faults.length} fault${faults.length === 1 ? '' : 's'}`
  );
  // Nothing read is no pass.
  if (seen.manifests === 0 || seen.files === 0) {
    console.log('instant-lint-audit: no manifest or no source was read, so this run proves nothing');
    return 1;
  }
  return faults.length ? 1 : 0;
}

process.exitCode = main(process.argv.slice(2));
