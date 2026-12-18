import fs from 'node:fs';
import path from 'node:path';
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { createHash, randomUUID, verify } from 'node:crypto';
import { createRequire } from 'node:module';
const digestOf = file => file.digest ??= createHash('sha256').update(file.bytes).digest('hex');
const setDigest = rows => rows.reduce((hash, [name, file]) => hash.update(JSON.stringify([name, digestOf(file)]) + '\n'), createHash('sha256')).digest('hex');
const need = createRequire(import.meta.url), memo = new Map(), once = (key, make) => memo.get(key) ?? memo.set(key, make()).get(key);
const pins = Object.fromEntries(`marked 7c3f61c63686caa3a60de55b21f11bfc113f68c22dc30d0ede83dc9354e7b7ed
web-tree-sitter 466a0bb3dc12bee79b4ba7ac22b615b4e651ee68f9c8065ba0ed5852a6b87d76
yaml 847080e4565607db17e765fbc7c41c738fb92e25283bcd2e647e1c3e341ab2ba
prettier/plugins/babel.js 5de15e08a4d2d0897d64b8895d0fc1c3c11ed0cf454d6edfcdeda59275669bfa
@lumis-sh/wasm-javascript/tree-sitter-javascript.wasm ec8cceda8d6fb9078ab0dcf5ca2198646d9df3db9df086647e8d0a67929aa16e
@lumis-sh/wasm-bash/tree-sitter-bash.wasm 41ed9faa206f7e09071023eb19c588a2b6c4d197d3307b817e71b5d99717a16f
@lumis-sh/wasm-kotlin/tree-sitter-kotlin.wasm 6f5e62178104436402ed7b65f9df01a57bea4af6a83200a17f5fa2e10515b05e
@lumis-sh/wasm-python/tree-sitter-python.wasm 848b5c3f0603eb3f73d5dce7e7d007b78189e5693f67eb49a7c43a9a6160706b
@lumis-sh/wasm-toml/tree-sitter-toml.wasm 06a95df7228e3af389b9963d611556fc591dccd63adb275a6177beff89681332
@lumis-sh/wasm-gitignore/tree-sitter-gitignore.wasm c6f7e0fccf0bb6236edefb0b1fd9a03de08b64c2305002b6679b31f88ee738c6
tree-sitter-rust/tree-sitter-rust.wasm be18793fd53f282683d3ea23151bd54bb22bb6f023f6abb37dca8b65fc620093
tree-sitter-jq/tree-sitter-jq.wasm 92a48381f8be8393d9b26e300a6541b4b8772f34be5b7c5432ecec55180b0722`.split('\n').map(row => row.split(' ')));
// A pin digests the installed package holding its entry, and the entry its spec selects; a link inside it is refused.
const pinned = spec => once(spec, () => {
  const name = spec.match(/^(@[^/]+\/)?[^/]+/)[0], refusal = 'unpinned dependency ' + spec + ': install it as Hull template/hull.yml does';
  const installed = need.resolve.paths(spec).map(base => path.join(base, name)).find(file => fs.existsSync(file));
  assert(installed && fs.existsSync(path.join(installed, spec.slice(name.length + 1))), refusal);
  const root = fs.realpathSync(installed);
  const files = [], dirs = [''];
  for (const dir of dirs) {
    for (const entry of fs.readdirSync(path.join(root, dir), { withFileTypes: true })) {
      const item = path.join(dir, entry.name);
      if (entry.isDirectory()) dirs.push(item);
      else { assert(entry.isFile(), refusal + ': ' + item); files.push(item); }
    }
  }
  const file = need.resolve(spec), entry = path.relative(root, file);
  assert(files.includes(entry), refusal);
  const rows = files.sort().map(item => [item, { bytes: fs.readFileSync(path.join(root, item), { flag: fs.constants.O_NOFOLLOW }) }]);
  assert.equal(setDigest([[spec, { bytes: entry }], ...rows]), pins[spec], refusal);
  return file;
});
const { Marked } = need(pinned('marked'));
const markdown = new Marked({ gfm: true, extensions: [{
  name: 'displayMath', level: 'block', start: source => source.indexOf('$$'),
  tokenizer(source) {
    const match = /^\$\$\n([\s\S]*?)\n\$\$(?:\n|$)/.exec(source);
    if (match) return { type: 'displayMath', raw: match[0], text: match[1] };
  },
}] });
const slug = text => text.toLowerCase().replace(/<[^>]*>/g, '').replace(/\[([^\]]*)\]\([^)]*\)/g, '$1')
  .replace(/[^\p{L}\p{N}_\-\s]/gu, '').replace(/ /g, '-');
const utf8 = new TextDecoder('utf-8', { fatal: true, ignoreBOM: true }), forbidden = /[\p{Cc}\\]/u;
const markdownPage = file => /\.(md|markdown|mdown|mkd|mkdn|mkdown)$/i.test(file);
const scoreFile = '.hull/score.json', mapFile = '.hull/map.toml', noMap = { components: Object.create(null), declaredProduction: [], freshness: {} };
const boundaryFields = ['commands', 'config', 'deps', 'public', 'uses'];
const quoted = /"(?:[^"\\\n]|\\(?:["\\bfnrt]|u[0-9a-fA-F]{4}))*"/.source;
const section = '\\[components\\.([a-z][a-z0-9_-]*)\\]', assignment = '([a-z]+)[ \\t]*=[ \\t]*(' + quoted + '|\\[(?:' + quoted + '|[\\s,])*\\]|\\d+)';
const mapRow = new RegExp('^(?:' + section + '|(\\[freshness\\])|' + assignment + ')[ \\t]*(?:\\n|$)');
const freshRow = new RegExp('^([^\\S\\n]*(' + quoted + ')[ \\t]*=[ \\t]*\\[[ \\t]*")([a-f0-9]{64}|)("(?:[ \\t]*,[ \\t]*' + quoted + ')+[ \\t]*,?[ \\t]*\\])[^\\S\\r\\n]*(?:#[^\\r\\n]*)?(?=\\r?$)');
const textList = (value, accepts = Boolean) => Array.isArray(value) && value.every(item =>
  typeof item === 'string' && item.trim() === item && item.length > 0 && !/[\x00-\x1f]/.test(item) && accepts(item));
const count = value => Number.isSafeInteger(value) && value >= 0;
const relative = file => typeof file === 'string' && !/[\x00-\x1f\\]/.test(file) && file.split('/').every(piece => piece && piece !== '.' && piece !== '..');
const pattern = value => relative(value) && value.split('/').every((piece, index, pieces) =>
  !piece.includes('*') || piece === '*' || (piece === '**' && index === pieces.length - 1));
function parseMap(source, files, migration) {
  let input = source.replace(/\r\n/g, '\n').replace(/"(?:[^"\\\n]|\\.)*"|#[^\n]*/g, token => token.startsWith('#') ? '' : token).trim();
  const components = Object.create(null), top = Object.create(null);
  let table = top, freshness;
  while (input) {
    const row = table === freshness && freshRow.exec(input.split('\n', 1)[0]);
    const [match, name, header, key, value] = row ? [] : mapRow.exec(input) ?? [];
    assert(row || match, 'unsupported map syntax near ' + JSON.stringify(input.split('\n', 1)[0]));
    if (row) {
      const [, , quotedPage, digest, tail] = row;
      const page = JSON.parse(quotedPage), entry = JSON.parse('["' + digest + tail.replace(/,\s*\]$/, ']'));
      assert(markdownPage(page) && !Object.hasOwn(table, page) &&
        entry.slice(1).every(file => file !== page && file !== mapFile), 'invalid freshness row ' + page);
      table[page] = entry;
    } else if (header) {
      assert(!freshness, 'duplicate freshness table');
      table = freshness = Object.create(null);
    } else if (name) {
      assert(!Object.hasOwn(components, name), 'duplicate component ' + name);
      table = components[name] = Object.create(null);
    } else {
      assert(table !== freshness, 'expected a quoted freshness row');
      assert(!Object.hasOwn(table, key), 'duplicate map key ' + key);
      table[key] = JSON.parse(value.replace(/,\s*\]$/, ']'));
    }
    input = input.slice((row?.[0] ?? match).length).trimStart();
  }
  assert(Object.keys(top).every(key => key === 'docs' && textList(top.docs, pattern)), 'invalid legacy docs declaration');
  assert(Object.keys(components).length, 'map needs at least one component');
  const lists = ['names', ...boundaryFields], lineTypes = ['production', 'tests'];
  const fields = ['layer', 'role', 'paths', 'budget', 'productionbudget', 'testexcess', 'page', 'nonhandwritten', ...lineTypes, ...lists];
  const declaredProduction = Object.values(components).flatMap(component => component.production ?? []);
  const ranked = Object.values(components).some(component => component.layer !== undefined);
  for (const [name, component] of Object.entries(components)) {
    assert(!ranked || count(component.layer), 'invalid layer for component ' + name);
    const { role, paths, budget, productionbudget, page } = component;
    assert(Object.keys(component).every(key => fields.includes(key)) && textList([role]) && (migration || /^[a-z][a-z0-9-]*$/.test(role)) &&
      textList(paths, pattern) && paths.length && count(budget ?? productionbudget) && (budget === undefined || productionbudget === undefined) && (component.testexcess === undefined || count(component.testexcess)) &&
      lists.every(key => !Object.hasOwn(component, key) || textList(component[key])) &&
      (page === undefined || (relative(page) && markdownPage(page))), 'invalid map fields for component ' + name);
    for (const field of lineTypes) {
      if (migration) component[field] ??= migration[name]?.[field] ?? [];
      assert(textList(component[field], pattern) && (migration || !component[field].some(glob => addsCoverage(paths, glob))),
        'invalid ' + field + ' paths for component ' + name);
    }
    if (component.nonhandwritten !== undefined) assert(textList(component.nonhandwritten, file =>
      relative(file) && matches(paths, file) && files.get(file)?.bytes), 'invalid nonhandwritten paths for component ' + name);
    for (const key of ['deps', 'public', 'nonhandwritten']) if (component[key]) component[key] = new Set(component[key]);
    if (component.uses) component.uses = new Map(component.uses.map(token => [token, null]));
  }
  return { components, declaredProduction, ranked, freshness: freshness ?? {} };
}
function pathsAgree(left, right, relation = 'contains') {
  const a = left.split('/'), b = right.split('/');
  for (let index = 0; index < Math.min(a.length, b.length); index++) {
    const x = a[index], y = b[index];
    if (x === '**') return true;
    if (y === '**' && relation !== 'literal') return relation === 'overlaps';
    if (x !== y && x !== '*' && !(y === '*' && relation === 'overlaps')) return false;
  }
  return a.length === b.length;
}
const matches = (patterns, value, relation = 'literal') => patterns.some(glob => pathsAgree(glob, value, relation));
function addsCoverage(previous, glob) {
  while (!matches(previous, glob, 'contains')) {
    // A recursive tail covers one segment and all deeper tails.
    const level = glob.slice(0, -1);
    if (!glob.endsWith('**') || !matches(previous, level, 'contains')) return true;
    glob = level + '/**';
  }
  return false;
}
const git = (root, args, encoding = 'utf8', input) => execFileSync('git', ['--no-replace-objects', ...args], {
  cwd: root, encoding, input, maxBuffer: 64 * 1024 * 1024, stdio: 'pipe', env: { ...process.env, GIT_GRAFT_FILE: '/dev/null' },
});
const blob = (mode, bytes) => mode === '120000' ? { mode, link: bytes, linkHash: 'link:' + digestOf({ bytes }) } : { mode, bytes };
function inventory(root, tree, lost, listing = '-rtz') {
  const list = (...args) => git(root, args, 'latin1').split('\0').filter(Boolean).flatMap(row => {
    try { return utf8.decode(Buffer.from(row, 'latin1')); } catch (error) { lost(error); return []; }
  });
  const files = new Map(), blobs = [], names = new Set();
  const validate = oid => git(root, ['hash-object', '-t', 'tree', '--stdin'], null, git(root, ['cat-file', 'tree', oid], null));
  for (const row of tree ? list('ls-tree', listing, validate(tree).toString().trim()) : list('ls-files', '-z', '--stage')) {
    const tab = row.indexOf('\t'), file = row.slice(tab + 1);
    const [mode, second, third] = row.slice(0, tab).split(' ');
    if (mode === '160000') files.set(file, { mode, gitlink: tree ? third : second });
    else if (mode === '040000') validate(third);
    else if (tree) blobs.push([mode, third, file]);
    else names.add(file);
  }
  if (tree && blobs.length) {
    // Read raw blobs so checkout filters and export attributes cannot change the measurement.
    const body = git(root, ['cat-file', '--batch'], null, blobs.map(([, oid]) => oid).join('\n') + '\n');
    let start = 0;
    for (const [mode, oid, file] of blobs) {
      const end = body.indexOf(10, start), size = Number(body.toString('ascii', start, end).split(' ')[2]);
      if (end >= 0 && count(size) && size < body.length - end) {
        files.set(file, blob(mode, body.subarray(end + 1, end + 1 + size)));
        start = end + size + 2;
        continue;
      }
      lost(new Error('unreadable Git blob ' + oid));
      if (end < 0 || Number.isFinite(size)) break;
      start = end + 1;
    }
  } else if (!tree) {
    for (const file of list('ls-files', '-z', '--others', '--exclude-standard')) names.add(file);
    for (const file of [...names.difference(files)].sort()) try {
      const absolute = path.join(root, file), stat = fs.lstatSync(absolute, { throwIfNoEntry: false });
      if (stat?.isSymbolicLink() && fs.realpathSync.native(path.dirname(absolute)) === path.dirname(absolute))
        files.set(file, blob('120000', fs.readlinkSync(absolute, { encoding: 'buffer' })));
      else if (stat?.isFile() && fs.realpathSync(absolute) === absolute)
        files.set(file, blob(stat.mode & 0o100 ? '100755' : '100644', fs.readFileSync(absolute)));
    } catch (error) { lost(error); }
  }
  return files;
}
const regularFile = (file, value) => value || assert.fail('expected a regular file at ' + file);
const text = (files, file) => regularFile(file, files.get(file)?.bytes).toString('utf8');
const contentId = file => file?.bytes ? digestOf(file) : file?.gitlink ?? file?.linkHash;
const fileId = file => file && file.mode + ':' + contentId(file);
const union = (before, after) => new Set([...(before?.keys() ?? []), ...after.keys()]);
// Token measure. Each charged text costs max(lexical words, ceil(static UTF-8 bytes / 16)); a pinned grammar charges named leaves, or comments if more.
const parserOf = lang => once(lang, async () => {
  const { Parser, Language } = need(pinned('web-tree-sitter')), parser = (await once('init', () => Parser.init()), new Parser());
  parser.setLanguage(await Language.load(pinned(Object.keys(pins).find(spec => spec.endsWith('/tree-sitter-' + lang + '.wasm')))));
  return parser;
});
const babel = () => need(pinned('prettier/plugins/babel.js')).parsers, yaml = () => need(pinned('yaml'));
const lexeme = /[\p{L}_][\p{L}\p{N}_]*|0[xX][\da-fA-F_]+|0[bBoO][\d_]+|(?:\d[\d_]*(?:\.\d[\d_]*)?|\.\d[\d_]*)(?:[eE][+-]?\d+)?|\p{N}+/gu;
const escape = /\\(?:x([\da-fA-F]{2})|u\{([\da-fA-F]{1,6})\}|u([\da-fA-F]{4})|U([\da-fA-F]{8}))|\\\r?\n/g;
const named = (_, ...hex) => {
  const digits = hex.slice(0, 4).find(Boolean), code = parseInt(digits ?? '', 16);
  return !digits ? '' : code <= 0x10ffff && (code < 0xd800 || code > 0xdfff) ? String.fromCodePoint(code) : ' ';
};
const payloadCost = (text, bytes = Buffer.byteLength(text)) => Math.max((text.match(lexeme) ?? []).length, Math.ceil(bytes / 16));
const cost = (text, holes = 0) => payloadCost(String(text).replace(escape, named), Buffer.byteLength(text) - holes);
const lit = (text, holes) => Math.max(1, cost(text, holes));
const comment = node => node.type === 'comment' || node.type.endsWith('_comment');
const textAtoms = new Set('string template_string string_literal concatenated_string quoted_key'.split(' '));
const scalars = Object.fromEntries(Object.entries({ javascript: 'number true false null', jq: 'number true false null', python: 'integer float true false none',
  kotlin: 'character_literal integer_literal real_literal hex_literal bin_literal long_literal unsigned_literal boolean_literal null',
  toml: 'integer float boolean offset_date_time local_date_time local_date local_time' }).map(([lang, types]) => [lang, new Set(types.split(' '))]));
const holeTypes = new Set('template_substitution interpolated_expression interpolated_identifier interpolation format_expression'.split(' '));
const addition = new Set(['binary_operator', 'binary_expression', 'additive_expression', 'string_concat']);
const cdecode = text => text.replace(/\\(?:x([\da-fA-F]{1,2})|u\{([\da-fA-F]+)\}|u([\da-fA-F]{4})|U([\da-fA-F]{8})|([0-7]{1,3})|(\r?\n)|([\s\S]))/g, (_, x, braced, u, long, octal, newline, other) => {
  const code = x ?? braced ?? u ?? long;
  if (code) return String.fromCodePoint(parseInt(code, 16));
  return octal ? String.fromCharCode(parseInt(octal, 8)) : newline ? '' : { n: '\n', t: '\t', r: '\r', b: '\b', f: '\f', v: '\v', a: '\x07', e: '\x1b' }[other] ?? other;
});
function rustLiteral(node) {
  if (node.type === 'raw_string_literal')
    return Math.max(1, payloadCost(node.namedChildren.find(child => child.type === 'string_content')?.text ?? ''));
  const text = node.text, start = text.search(/['"]/), bytes = start > 0;
  const chunks = [];
  const simple = { n: '\n', r: '\r', t: '\t', 0: '\0', '"': '"', "'": "'", '\\': '\\' };
  const body = text.slice(start + 1, -1).replaceAll('\r\n', '\n');
  for (const [part, hex, scalar, continuation, other] of body.matchAll(/[^\\]+|\\(?:x([\da-fA-F]{2})|u\{([\da-fA-F_]+)\}|(\n[ \t\r\n]*)|([\s\S]))?/g)) {
    if (hex && bytes) chunks.push(Buffer.from([parseInt(hex, 16)]));
    else if (hex || scalar) {
      const code = parseInt((hex ?? scalar).replaceAll('_', ''), 16);
      assert(code <= 0x10ffff && (code < 0xd800 || code > 0xdfff), 'invalid Rust Unicode scalar');
      chunks.push(Buffer.from(String.fromCodePoint(code)));
    } else if (!continuation) chunks.push(Buffer.from(simple[other] ?? part));
  }
  const payload = Buffer.concat(chunks);
  return Math.max(1, payloadCost(payload.toString('utf8'), payload.length));
}
// Only same-type literal joins fold into one literal.
function stringKind(node, lang) {
  if (textAtoms.has(node.type) && node.type !== 'quoted_key') {
    if (lang === 'python' && node.type === 'concatenated_string') {
      const kinds = node.namedChildren.filter(child => !comment(child)).map(child => stringKind(child, lang));
      return kinds.length && kinds.every(kind => kind === kinds[0]) ? kinds[0] : undefined;
    }
    return lang === 'python' && /^[rbf]*b[rbf]*["']/i.test(node.text) ? 'bytes' : 'text';
  }
  const kids = node.namedChildren.filter(child => !comment(child) && child.type !== 'concatenating_space');
  if (node.type === 'parenthesized_expression' || node.type === 'grouping') return kids.length === 1 ? stringKind(kids[0], lang) : undefined;
  if (!addition.has(node.type) || kids.length !== 2 || (node.type !== 'string_concat' && !node.children.some(child => !child.isNamed && child.type === '+'))) return;
  const [left, right] = kids.map(child => stringKind(child, lang));
  if (left === right) return left;
}
// Static text of one literal with holes replaced by NUL, and its hole nodes.
async function literal(node, lang, holes) {
  if (node.type === 'concatenated_string' || node.type === 'parenthesized_expression' || node.type === 'grouping' || addition.has(node.type)) {
    let text = '';
    for (const child of node.namedChildren) if (!comment(child) && child.type !== 'concatenating_space') text += await literal(child, lang, holes);
    return text;
  }
  const inner = node.namedChildren.filter(child => holeTypes.has(child.type));
  holes.push(...inner);
  if (lang === 'javascript') {
    const { type, value, quasis } = (await babel().babel.parse('(' + node.text + ')', {})).program.body[0].expression;
    return type === 'StringLiteral' ? value : quasis.map(quasi => quasi.value.cooked ?? quasi.value.raw).join('\0');
  }
  let text = node.text;
  for (const hole of [...inner].reverse()) text = text.slice(0, hole.startIndex - node.startIndex) + '\0' + text.slice(hole.endIndex - node.startIndex);
  if (lang === 'python') {
    const [, prefix, , body] = /^([A-Za-z]*)("""|'''|"|')([\s\S]*)\2$/.exec(text) ?? assert.fail(text);
    return /r/i.test(prefix) ? body : cdecode(body);
  }
  if (lang === 'kotlin') return text.startsWith('"""') ? text.slice(3, -3) : cdecode(text.slice(1, -1));
  if (lang === 'toml') return text.startsWith("'") ? text.replace(/^'''\n?|'''$|^'|'$/g, '') : cdecode(text.replace(/^"""\n?|"""$|^"|"$/g, '').replace(/\\\s*\n\s*/g, ''));
  return cdecode(text.slice(1, -1));
}
async function walk(node, lang) {
  if (comment(node)) return 0;
  if (lang === 'rust' && ['string_literal', 'raw_string_literal', 'char_literal'].includes(node.type)) return rustLiteral(node);
  if (textAtoms.has(node.type) || (lang !== 'rust' && addition.has(node.type) && stringKind(node, lang))) {
    const holes = [];
    let total = lit(await literal(node, lang, holes), holes.length);
    for (const hole of holes) total += Math.max(1, await leaves(hole, lang));
    return total;
  }
  if (scalars[lang]?.has(node.type) || node.type === 'regex' || node.type === 'bare_key') return lit(node.text);
  if (lang === 'gitignore' && node.type === 'pattern') return lit(node.text.replace(/\\(.)/g, '$1'));
  // A named node without named children is a leaf, so `[]` and `()` cost like `""`.
  if (!node.namedChildCount) return node.isNamed && node.endIndex > node.startIndex ? lit(node.text) : 0;
  return leaves(node, lang);
}
const leaves = async (node, lang) => { let total = 0; for (const child of node.children) total += await walk(child, lang); return total; };
const spans = pairs => {
  const merged = [];
  for (const [start, end] of pairs.sort((a, b) => a[0] - b[0] || b[1] - a[1])) {
    if (end <= start) continue;
    if (merged.length && start <= merged.at(-1)[1]) merged.at(-1)[1] = Math.max(merged.at(-1)[1], end); else merged.push([start, end]);
  }
  return merged;
};
const after = (sorted, at) => {
  let low = 0, high = sorted.length;
  while (low < high) { const mid = (low + high) >> 1; if (sorted[mid][0] <= at) low = mid + 1; else high = mid; }
  return low;
};
const covers = (merged, start, end) => { const found = after(merged, start); return found > 0 && start < merged[found - 1][1] && end <= merged[found - 1][1]; };
// Bash: shfmt's tree names the words, so quoting and escaping cannot move a word boundary. Tree-sitter's named leaves cover the rest.
function bashCharge(source, root) {
  const shfmt = once('shfmt', () => {
    const file = process.env.HULL_SHFMT;
    assert(file && fs.statSync(file, { throwIfNoEntry: false })?.isFile() && 'c31548693de6584e6164b7ed5fbb7b4a083f2d937ca94b4e0ddf59aa461a85e4 d903802e0ce3ecbc82b98512f55ba370b0d37a93f3f78de394f5b657052b33dd 6b67da16834a215cc8c565bfbcfaa0303809456d8cafad28cb2eeea35a88904d d9fbb2a9c33d13f47e7618cf362a914d029d02a6df124064fff04fd688a745ea a93c1ed5be25ce9dd0fd62c4cf0af7453740d234725877b973e6c6a8c7598500 5f3fe3fa6a9f766e6a182ba79a94bef8afedafc57db0b1ad32b0f67fae971ba4 92c1ef0af344a10f2cefe3ce4bc6793ae8b3719ac08fc01802bbd8eae105e534 c8bda517ba1c640ce4a715c0fa665439ddbe4357ba5e9b77b0e51e70e2b9c94b'.includes(digestOf({ bytes: fs.readFileSync(file) })), 'unpinned dependency shfmt: set HULL_SHFMT to mvdan/sh v3.12.0');
    return path.resolve(file);
  });
  const run = args => execFileSync(shfmt, args, { input: Buffer.from(source), encoding: 'utf8', maxBuffer: 256 * 1024 * 1024 });
  const offsets = new Map([[0, 0]]);
  let utf16 = 0, bytes = 0;
  for (const character of source) { utf16 += character.length; bytes += Buffer.byteLength(character); offsets.set(bytes, utf16); }
  const words = [], masks = [], empty = [], holes = [], span = node => [offsets.get(node.Pos.Offset), offsets.get(node.End.Offset)];
  function word(node) {
    const [from, to] = span(node), live = [], texts = [];
    let current = '';
    const part = (piece, quoted) => {
      if (piece.Type === 'Lit') {
        const value = piece.Value ?? '';
        current += quoted ? value.replace(/\\(["\\$\x60\n])/g, (_, c) => c === '\n' ? '' : c) : value.replace(/\\([\s\S])/g, (_, c) => c === '\n' ? '' : c);
      } else if (piece.Type === 'SglQuoted') current += (piece.Dollar ? ansi(piece.Value ?? '') : undefined) ?? piece.Value ?? '';
      else if (piece.Type === 'DblQuoted') for (const child of piece.Parts ?? []) part(child, true);
      else {
        texts.push(current); current = '';
        live.push(span(piece)); holes.push(span(piece)); collect(piece);
      }
    };
    for (const piece of node.Parts ?? []) part(piece, false);
    texts.push(current);
    let cursor = from;
    for (const [start, end] of live) { masks.push([cursor, start]); cursor = end; }
    masks.push([cursor, to]);
    words.push([from, to, lit(texts.join('\0'), live.length)]);
  }
  function collect(node, role) {
    if (!node || typeof node !== 'object') return;
    if (Array.isArray(node)) return node.forEach(value => collect(value, role));
    if (!node.Pos || !node.End) return Object.values(node).forEach(value => collect(value, role));
    if (role === 'Hdoc') return;
    if (node.Parts || node.Type === 'Word') return word(node);
    if ((role === 'Assigns' || role === 'Args') && node.Name && !node.Naked && !node.Value && !node.Array) empty.push(span(node));
    for (const [key, value] of Object.entries(node)) collect(value, node.Hdoc && key === 'Word' ? 'Delimiter' : key);
  }
  collect(JSON.parse(run(['-ln=bash', '--to-json'])));
  const hide = spans(masks), units = [];
  function visit(node) {
    if (node.type === 'heredoc_body') {
      const quoted = /['"\\]/.test(node.parent.children.find(child => child.type === 'heredoc_start')?.text ?? '');
      let text = node.text;
      const inner = node.namedChildren.filter(child => child.type !== 'heredoc_content');
      for (const child of [...inner].reverse()) text = text.slice(0, child.startIndex - node.startIndex) + '\0' + text.slice(child.endIndex - node.startIndex);
      units.push([node.startIndex, node.endIndex, lit(quoted ? text : text.replace(/\\\n/g, '').replace(/\\([$\x60\\])/g, '$1'), inner.length)]);
      inner.forEach(visit);
    } else if (node.childCount) node.children.forEach(visit);
    else if (!comment(node) && node.isNamed && node.endIndex > node.startIndex && !covers(hide, node.startIndex, node.endIndex)) units.push([node.startIndex, node.endIndex, lit(node.text)]);
  }
  visit(root);
  const all = [...units, ...words, ...empty.map(([from, to]) => [from, to, 1])];
  // An anonymous-only expansion, such as an empty substitution, counts one token. The word itself may coincide with its hole.
  const starts = all.map(([from, to]) => [from, to]).sort((a, b) => a[0] - b[0] || a[1] - b[1]);
  const inside = (from, to) => {
    for (let at = after(starts, from - 1); at < starts.length && starts[at][0] < to; at++) if (starts[at][1] <= to && (starts[at][0] > from || starts[at][1] < to)) return true;
    return false;
  };
  return all.reduce((total, unit) => total + unit[2], 0) + holes.filter(([from, to]) => !inside(from, to)).length;
}
// Conservative UTF-8 decoder for Bash ANSI-C words: an ambiguous or non-UTF-8 escape yields nothing.
function ansi(source) {
  const specials = { a: 7, b: 8, e: 27, E: 27, f: 12, n: 10, r: 13, t: 9, v: 11, "'": 39, '"': 34, '\\': 92, '?': 63 }, chunks = [];
  for (const token of source.match(/\\(?:x[\da-fA-F]{1,2}|u[\da-fA-F]{1,4}|U[\da-fA-F]{1,8}|[0-7]{1,3}|[\s\S])|[^\\]+/g) ?? []) {
    const kind = token[1];
    if (token[0] !== '\\') chunks.push(Buffer.from(token));
    else if (kind in specials) chunks.push(Buffer.from([specials[kind]]));
    else if (/[0-7]/.test(kind)) chunks.push(Buffer.from([parseInt(token.slice(1), 8) & 255]));
    else if (kind === 'x' && token.length > 2) chunks.push(Buffer.from([parseInt(token.slice(2), 16)]));
    else if ((kind === 'u' || kind === 'U') && token.length > 2) {
      const code = parseInt(token.slice(2), 16);
      if (code > 0x10ffff || (code >= 0xd800 && code <= 0xdfff)) return;
      chunks.push(Buffer.from(String.fromCodePoint(code)));
    } else return;
  }
  const bytes = Buffer.concat(chunks);
  try { return bytes.includes(0) ? undefined : utf8.decode(bytes); } catch { return undefined; }
}
function yamlCharge(source, notes) {
  const { parseDocument, isAlias, isScalar, isMap, Lexer } = yaml(), document = parseDocument(source, { version: '1.2', schema: 'core', intAsBigInt: true });
  assert.equal(document.errors.length + document.warnings.length, 0, 'refuse: yaml parse recovery');
  const value = node => {
    if (node === null) return 1;
    const anchor = node.anchor ? lit(node.anchor) : 0;
    if (isAlias(node)) return lit(node.source);
    if (isScalar(node)) return anchor + lit(String(node.value));
    return anchor + (isMap(node) ? node.items.reduce((sum, pair) => sum + value(pair.key) + value(pair.value), 0) : node.items.reduce((sum, item) => sum + value(item), 0));
  };
  for (const token of new Lexer().lex(source)) if (token[0] === '#') notes.push(token);
  return (document.contents === null && !/^---/m.test(source) ? 0 : value(document.contents));
}
const entities = { amp: '&', lt: '<', gt: '>', quot: '"', apos: "'", nbsp: '\u00a0' };
export const charge = async (lang, source, recovery, notes = []) => Math.max(await grammarCharge(lang, source, recovery, notes), cost(notes.join(' ')),
  Math.ceil(notes.reduce((bytes, note) => bytes - Buffer.byteLength(note), Buffer.byteLength(source)) / 16));
async function grammarCharge(lang, source, recovery, notes) {
  if (lang === 'text') return cost(source);
  if (lang === 'markdown') return cost(source.replace(/\\([!-\/:-@\[-`{-~])/g, '$1').replace(/&(#x[\da-f]+|#\d+|[a-z]+);/gi, (match, entity) =>
    entity[0] === '#' ? String.fromCodePoint(entity[1] === 'x' || entity[1] === 'X' ? parseInt(entity.slice(2), 16) : +entity.slice(1)) : entities[entity] ?? match));
  if (lang === 'yaml') return yamlCharge(source, notes);
  if (lang === 'json') {
    JSON.parse(source);
    const total = node => node.type === 'ObjectExpression' ? node.properties.reduce((sum, pair) => sum + total(pair.key) + total(pair.value), 0)
      : node.type === 'ArrayExpression' ? node.elements.reduce((sum, item) => sum + total(item), 0) : lit(node.type === 'StringLiteral' ? node.value : node.extra?.raw ?? String(node.value));
    return total((await babel().json.parse(source, {})).node);
  }
  const tree = (await parserOf(lang)).parse(source);
  try {
    if (lang === 'rust' && tree.rootNode.hasError) {
      recovery?.();
      return cost(source);
    }
    assert(!tree.rootNode.hasError, 'refuse: ' + lang + ' parse recovery');
    const find = node => comment(node) ? notes.push(node.text) : node.children.forEach(find);
    find(tree.rootNode);
    return lang === 'bash' ? bashCharge(source, tree.rootNode) : await walk(tree.rootNode, lang);
  } finally { tree.delete(); }
}
const grammarOf = new Map(Object.entries({ sh: 'bash', js: 'javascript', mjs: 'javascript', cjs: 'javascript', jq: 'jq', py: 'python', yaml: 'yaml', yml: 'yaml',
  md: 'markdown', toml: 'toml', json: 'json', kt: 'kotlin', kts: 'kotlin', rs: 'rust' })), interpreterOf = new Map(Object.entries({ bash: 'bash', sh: 'bash', node: 'javascript', python3: 'python', jq: 'jq' }));
// Grammar by extension, else by shebang, else text; a disagreement is refused.
function language(file, source) {
  const byName = grammarOf.get(/\.([^.\/]+)$/.exec(file)?.[1]) ?? (file.endsWith('.gitignore') ? 'gitignore' : undefined);
  const byShebang = interpreterOf.get(/^#![ \t]*(?:\/(?:usr\/)?bin\/env[ \t]+|\/(?:usr\/(?:local\/)?)?bin\/)([a-z0-9]+)[ \t]*\r?$/.exec(source.split('\n', 1)[0])?.[1]);
  assert(!(byName && byShebang && byName !== byShebang), 'refuse: extension and shebang disagree: ' + file);
  return byName ?? byShebang ?? 'text';
}
const textOf = bytes => { try { const text = utf8.decode(bytes); return text.includes('\0') ? null : text; } catch { return null; } };
// Charge every owned entry once. A link or gitlink is its target text; a link may not leave the tree.
async function price(files, components) {
  const owners = Object.values(components);
  for (const [file, entry] of files) {
    if (entry.link) {
      const target = textOf(entry.link);
      assert(target !== null && !target.startsWith('/') && !/^\.\.(?:\/|$)/.test(path.posix.normalize(path.posix.join(path.posix.dirname(file), target))), 'refuse: link leaves the tree: ' + file);
    }
    if (file === scoreFile || !owners.some(component => matches(component.paths, file))) continue;
    const source = entry.gitlink ?? textOf(entry.bytes ?? entry.link);
    if (source === null) assert(owners.some(component => component.nonhandwritten?.has(file)), 'refuse: non-text blob needs a nonhandwritten binding: ' + file);
    const measurement = source === null ? { tokens: 0 } : await once(JSON.stringify([file, contentId(entry)]), async () => {
      let recovered = false;
      const tokens = await charge(entry.bytes ? language(file, source) : 'text', source, () => { recovered = true; });
      return { tokens, recovered };
    });
    Object.assign(entry, measurement);
  }
}
function boundaries(entries, components, report) {
  const claims = new Map(), paths = [], duplicate = report('duplicateOwners'), issue = report('structure'), reach = report('reachIns');
  for (const [owner, component] of entries) {
    for (const [kind, values] of [['role', [component.role]], ['command', component.commands],
      ['config', component.config], ['name', component.names]]) for (const value of values ?? []) {
      const key = kind + ':' + value, owners = claims.get(key) ?? new Set();
      if (owners.has(owner)) issue('duplicate_' + kind, value, 'repeated claim', [owner]);
      owners.add(owner);
      claims.set(key, owners);
    }
    for (const glob of new Set(component.paths)) {
      for (const [other, prior] of paths) if (other !== owner && pathsAgree(glob, prior, 'overlaps'))
        duplicate('overlapping_paths', [prior, glob], undefined, [other, owner]);
      paths.push([owner, glob]);
    }
  }
  for (const [name, owners] of claims) if (owners.size > 1 && !name.startsWith('name:'))
    duplicate('duplicate_' + name.split(':')[0], name, [...owners].join(', '), owners);
  const unverified = (owner, detail) => issue('unverified_coverage', detail, undefined, [owner]);
  for (const [caller, component] of entries) {
    for (const field of boundaryFields) if (!component[field]) unverified(caller, 'missing ' + field);
    for (const dep of component.deps ?? []) {
      if (!components[dep]) unverified(caller, 'unknown dependency ' + dep);
      else if (component.layer < components[dep].layer) issue('upward_import', [caller, dep], undefined, [caller, dep]);
    }
    for (const name of union(component.public, component.uses ?? [])) {
      const owners = claims.get(name);
      const owner = owners?.size === 1 && !name.startsWith('role:') && owners.values().next().value;
      if (component.public?.has(name) && owner !== caller) unverified(caller, 'unowned public name ' + name);
      if (!component.uses?.has(name)) continue;
      component.uses.set(name, owner);
      if (!owner) unverified(caller, 'unresolved use ' + name);
      else if (caller !== owner && ((component.deps && !component.deps.has(owner)) ||
        components[owner].public?.has(name) === false))
        reach('reach_in', [caller, name], 'owner ' + owner, [caller, owner]);
    }
  }
}
function structure(files, components, entries, ownersOf, add) {
  const totals = new Map(entries.map(([name]) => [name, { total: 0, production: 0, tests: 0 }]));
  for (const [file, entry] of files) {
    const { tokens, recovered } = entry, owners = ownersOf(file);
    const [layer, other] = new Set(owners.map(name => components[name].layer));
    entry.layer = other === undefined ? layer ?? null : owners.join();
    if (!owners.length) add('unmapped_file', file);
    if (owners.length > 1) add('duplicate_path', file, owners.join(', '));
    if (!owners.length || tokens === undefined) continue;
    if (recovered) add('rust_parse_recovery', file, 'charged as text');
    for (const name of owners) {
      const { production, tests } = components[name], counts = totals.get(name);
      const isProduction = matches(production, file), isTest = matches(tests, file);
      if (isProduction && isTest) throw new Error('overlapping production and test paths for ' + name + ': ' + file);
      if (!components[name].nonhandwritten?.has(file)) counts.total += tokens;
      if (isProduction || isTest) counts[isProduction ? 'production' : 'tests'] += tokens;
    }
  }
  for (const [name, { budget, productionbudget }] of entries) {
    const charge = totals.get(name), { total, production } = charge;
    const used = budget === undefined ? production : total, limit = budget ?? productionbudget;
    if ((charge.spare = limit - used) < 0) add('budget_overrun', name, used + ' tokens > ' + limit, [name], used - limit);
  }
  return totals;
}
const words = text => text.replace(/\[([^\]]+)\]\([^)]*\)/g, '$1').replace(/<[^>]*>/g, '').match(/\S+/g)?.length ?? 0;
function prose(content, tokens, report) {
  function limit(text, size, label) {
    const length = words(text);
    if (length >= size) report(label + ' has ' + length + ' words: ' + text.slice(0, 70));
  }
  function visit(token) {
    const { type, text } = token;
    if (type === 'paragraph') limit(text, 60, 'paragraph');
    if (type === 'list') for (const item of token.items) limit(item.text, 30, 'bullet');
    if (type === 'table') for (const cell of token.rows.flat()) limit(cell.text, 60, 'table cell');
    if (type === 'blockquote') token.tokens.forEach(visit);
    if (type === 'code' && /[=∇∈]/.test(text) && (!token.lang || token.lang === 'text')) report('mathematical code block needs display LaTeX');
  }
  (tokens ?? markdown.lexer(content)).forEach(visit);
  if (/\x60[^\x60\n]*(?:\s=\s|∈|∇)[^\x60\n]*\x60/.test(content)) report('inline formula needs display LaTeX');
}
const markdownRefs = tokens => markdown.walkTokens(tokens, ({ type, href, text }) => type === 'link' || type === 'image'
  ? [{ href, image: type === 'image', alt: text }] : []);
function references(source, body, whole) {
  const refs = markdownRefs(body);
  if (whole !== body) {
    const group = tokens => Map.groupBy(tokens, ref => JSON.stringify(ref));
    const counts = group(refs);
    for (const [key, occurrences] of group(markdownRefs(whole))) refs.push(...occurrences.slice(counts.get(key)?.length ?? 0));
  }
  for (const [tag] of source.matchAll(/<(?:a|img|source|video)\b[^>]*?\b(?:href|src|poster)=["'][^"']+["'][^>]*>/g))
    for (const [, href] of tag.matchAll(/\b(?:href|src|poster)=["']([^"']+)["']/g))
      refs.push({ href, image: tag.startsWith('<img'), alt: /\balt=["']([^"']*)/.exec(tag)?.[1] });
  return refs;
}
function splitPage(source) {
  const header = /^---\r?\n[\s\S]*?^---(?:\r?\n|$)/m.exec(source);
  return header?.index === 0 ? source.slice(header[0].length) : source;
}
function resolve(files, dirs, target, materialize) {
  const parts = target.split('/').reverse();
  let at = '.', hops = 0;
  while (parts.length) {
    const part = parts.pop();
    if (!dirs.has(at)) return;
    materialize?.(at);
    if (!part || part === '.') continue;
    at = path.posix.join(at, part);
    const bytes = files.get(at)?.link;
    if (!bytes) continue;
    const link = utf8.decode(bytes);
    if (!link || forbidden.test(link) || ++hops > 40) return;
    materialize?.(at, bytes, true);
    at = path.posix.dirname(at);
    parts.push(...link.split('/').reverse());
  }
  return files.get(at)?.bytes && at;
}
const freshnessInputs = row => [...new Set(row.slice(1))].sort();
function freshness(files, rows, page, row) {
  regularFile(page, files.get(page)?.bytes);
  return setDigest(freshnessInputs(row).flatMap(file => {
    const entry = files.get(file), child = rows[file];
    regularFile(file, entry?.bytes);
    return child ? [[file, entry], [file + '\0', { bytes: child[0] }]] : [[file, entry]];
  }));
}
function documentation(files, entries, ownersOf, add, root, projection, rows) {
  const claims = new Set(entries.map(([, component]) => component.page)), cache = new Map(), dirs = new Set(['.']), written = new Set();
  for (const [name, { page }] of entries) if (!files.get(page)?.bytes) add('missing_page', name, page, [name]);
  for (const file of files.keys()) for (let dir = path.posix.dirname(file); !dirs.has(dir); dir = path.posix.dirname(dir)) dirs.add(dir);
  const materialize = projection ? (file, bytes, link) => {
    if (written.has(file)) return;
    const destination = path.join(root(), file);
    fs.mkdirSync(bytes ? path.dirname(destination) : destination, { recursive: true });
    if (link) fs.symlinkSync(bytes, destination);
    else if (bytes) fs.writeFileSync(destination, bytes, { flag: 'wx' });
    written.add(file);
  } : undefined;
  const headingsOf = tokens => tokens.filter(token => token.type === 'heading');
  const ids = headings => new Set([...Map.groupBy(headings, token => slug(token.text))]
    .flatMap(([id, group]) => group.map((_, i) => i ? id + '-' + i : id)));
  function readPage(file) {
    if (cache.has(file)) return cache.get(file);
    const source = utf8.decode(files.get(file).bytes), body = splitPage(source);
    const tokens = markdown.lexer(body), whole = source === body ? tokens : markdown.lexer(source);
    const headings = headingsOf(tokens), visible = ids(headings), anchors = whole === tokens ? visible : visible.intersection(ids(headingsOf(whole)));
    return cache.set(file, { body, tokens, headings, anchors, refs: references(source, tokens, whole) }).get(file);
  }
  for (const file of union(dirs, files).values().filter(markdownPage)) {
    const broken = detail => add('link', file, detail);
    if (!files.get(file)?.bytes) { broken('expected regular Markdown source'); continue; }
    if (!claims.has(file) && !ownersOf(file).length) add('orphan_page', file);
    let page;
    try { page = readPage(file); } catch (error) { broken(error.message); continue; }
    const { body, tokens, headings, refs } = page;
    const content = body.replace(/\r\n/g, '\n').replace(/<!--[\s\S]*?-->/g, '');
    prose(content, content === body ? tokens : null, detail => add('prose', file, detail));
    if (headings.filter(h => h.depth === 1).length !== 1) add('prose', file, 'expected one H1');
    for (let i = 1; i < headings.length; i++) if (headings[i].depth > headings[i - 1].depth + 1)
      add('prose', file, 'skipped heading level: ' + headings[i].text);
    for (const { href, image, alt } of refs) {
      if (image && !alt?.trim()) broken('image lacks description');
      if (/^(?:https?:|mailto:)/.test(href)) continue;
      try {
        const [location, fragment = ''] = href.split('#');
        const decoded = decodeURIComponent(location.split('?')[0]), hash = decodeURIComponent(fragment);
        if (decoded.startsWith('/') || forbidden.test(decoded)) throw new Error('invalid local path');
        const target = location ? path.posix.join(path.posix.dirname(file), decoded) : file, real = resolve(files, dirs, target, materialize);
        const { bytes } = files.get(real);
        materialize?.(real, bytes);
        const directory = root(), operand = path.join(directory, target), canonical = path.join(directory, real);
        if (!fs.existsSync(operand) || fs.realpathSync.native(operand) !== canonical ||
          !fs.statSync(operand).isFile() || !fs.readFileSync(operand).equals(bytes)) throw new Error('unverified local target');
        const anchors = (markdownPage(target) || markdownPage(real)) && readPage(real).anchors;
        if (hash && markdownPage(target) && !anchors.has(hash)) throw new Error('missing fragment');
      } catch (error) { broken((error.code ?? error.message) + ' ' + href); }
    }
  }
  for (const [page, row] of Object.entries(rows)) try {
    if (freshness(files, rows, page, row) !== row[0]) add('stale_page', page, 'missing or mismatched freshness digest');
  } catch (error) { add('stale_page', page, error.message); }
}
function checkLoosening(before, after, fail, files, moved) {
  const prior = Object.values(before.components), priorPaths = prior.flatMap(component => component.paths);
  const review = [], added = (globs, baseline) => globs.filter(glob => addsCoverage(baseline, glob));
  function checkCoverage(globs, baseline, message) {
    for (const glob of added(globs, baseline)) fail(message + glob);
  }
  for (const [name, component] of Object.entries(after.components)) {
    const previous = before.components[name];
    if (previous) {
      if (component.productionbudget !== undefined) checkCoverage(previous.production, component.production, name + ' drops production path ');
      checkCoverage(component.production, previous.production, name + ' adds production path ');
      checkCoverage(previous.tests, component.tests, name + ' drops test path ');
    }
    for (const file of component.nonhandwritten ?? []) if (!previous?.nonhandwritten?.has(file)) review.push(['nonhandwritten path', name, null, file]);
    for (const glob of added(component.paths, previous?.paths ?? priorPaths)) review.push(['path', name, null, glob]);
  }
  const renamed = new Map([...moved].map(([next, old]) => [old, next]));
  const surviving = file => files.has(file) ? file : renamed.get(file);
  for (const page of Object.keys(before.freshness).sort()) {
    const next = surviving(page);
    if (!next) continue;
    const row = after.freshness[next];
    if (!row) {
      review.push(['freshness', page, null, null]);
      continue;
    }
    const inputs = new Set(row.slice(1));
    for (const file of freshnessInputs(before.freshness[page])) {
      const at = surviving(file);
      if (at && !inputs.has(at)) review.push(['freshness', page, file, null]);
    }
  }
  return review;
}
function moves(before, after) {
  const uniqueChanges = (files, other) => Map.groupBy(files.keys(), file => contentId(files.get(file))).entries()
    .filter(([, paths]) => paths.length === 1 && !other.has(paths[0])).map(([id, [file]]) => [id, file]);
  const old = new Map(uniqueChanges(before, after));
  return new Map(uniqueChanges(after, before).filter(([id]) => old.has(id)).map(([id, file]) => [file, old.get(id)]));
}
function measure(files, map, facts, repo, projection, moved = new Map(), record) {
  const entries = Object.keys(map.components).sort().map(name => [name, map.components[name]]);
  const ownersOf = file => entries.filter(([, component]) => matches(component.paths, file)).map(([name]) => name);
  const totals = { structure: 0, docs: 0, duplicateOwners: 0, reachIns: 0, components: entries.length };
  const findings = Object.create(null);
  const report = category => (kind, subject, detail, owners, weight = 1) => {
    if (totals[category] !== null) totals[category]++;
    if (kind === 'unverified_coverage') totals.reachIns = null;
    const rule = category + '/' + kind, address = owners || category === 'docs' ? subject : moved.get(subject) ?? subject;
    const identity = rule + ' ' + JSON.stringify([owners ? [...new Set(owners)].sort() : ownersOf(subject), address]);
    findings[identity] = (findings[identity] ?? 0) + weight;
    record?.(rule, JSON.stringify(subject), detail ?? '');
  };
  boundaries(entries, map.components, report);
  const components = structure(files, map.components, entries, ownersOf, report('structure'));
  Object.assign(facts, { totals, findings, useCoverage: { basis: 'declared', uncheckedCallerInventories: entries.length } });
  let temporary;
  const root = () => projection ? temporary ??= fs.mkdtempSync(path.join(repo, '.hull-links-')) : repo;
  try { documentation(files, entries, ownersOf, report('docs'), root, projection, map.freshness); }
  finally { if (temporary) fs.rmSync(temporary, { recursive: true, force: true }); }
  return components;
}
function atomicWrite(file, content) {
  const current = fs.lstatSync(file, { throwIfNoEntry: false }), temp = file + '.' + randomUUID() + '.tmp';
  if (current) regularFile(file, current.isFile());
  try {
    fs.writeFileSync(temp, content, { flag: 'wx', mode: current ? current.mode & 0o777 : 0o666 });
    if (current) fs.chmodSync(temp, current.mode & 0o777);
    fs.renameSync(temp, file);
  } finally { fs.rmSync(temp, { force: true }); }
}
function stampPages(destination, files, rows, requested) {
  const digests = new Map(requested.map(page => {
    assert(Object.hasOwn(rows, page), 'expected a maintained Markdown page: ' + page);
    return [page, freshness(files, rows, page, rows[page])];
  }));
  const input = utf8.decode(files.get(mapFile).bytes);
  atomicWrite(destination, input.replace(/[^\n]+/g, line => line.replace(freshRow, (row, prefix, key, digest) => {
    const next = digests.get(JSON.parse(key));
    return next ? prefix + next + row.slice(prefix.length + digest.length) : row;
  })));
}
async function main(verb, tail, receipt) {
  const options = new Map(), pages = [], tokens = tail.values();
  for (const arg of tokens) {
    if (arg.startsWith('--')) {
      const { value } = tokens.next();
      assert(['--root', '--state', '--base'].includes(arg) && value && !value.startsWith('--') && !options.has(arg), 'invalid option ' + arg);
      options.set(arg, value);
    } else pages.push(arg);
  }
  const ref = options.get('--base'), alternate = options.get('--state');
  assert(['check', 'init', 'stamp'].includes(verb) && (verb === 'stamp') === Boolean(pages.length) && (!alternate || verb === 'init') && (!ref || verb === 'check'),
    'usage: hull.mjs check [--base REF] | init [--state DIR] | stamp PAGE... (each accepts --root DIR)');
  const repo = fs.realpathSync(git(path.resolve(options.get('--root') ?? '.'), ['rev-parse', '--show-toplevel']).trim());
  if (receipt) receipt.checker = digestOf({ bytes: fs.readFileSync(new URL(import.meta.url)) });
  const head = receipt && (git(repo, ['rev-parse', '--revs-only', 'HEAD^{commit}']).trim() || null);
  const target = ref ? git(repo, ['rev-parse', '--verify', '--quiet', '--end-of-options', ref + '^{commit}']).trim() : head;
  const base = target ? (receipt.base.tree = git(repo, ['rev-parse', target + '^{tree}']).trim()) : null;
  const tree = ref && (receipt.candidate.tree = git(repo, ['merge-tree', '--write-tree', target, head]).trim());
  const state = path.resolve(alternate ?? path.join(repo, '.hull')), stateMap = path.join(state, 'map.toml');
  if (!tree && !alternate && fs.realpathSync(state) !== state) throw new Error('.hull must be a project directory');
  let incomplete = false;
  const lost = error => { incomplete = true; record(diagnostic(error)); };
  const collect = (snapshot, listing) => { try { return inventory(repo, snapshot, lost, listing); } catch (error) { lost(error); return new Map(); } };
  if (ref && target !== head) collect(head, '-rdz');
  const files = collect(tree), before = base && collect(base);
  assert(receipt || !incomplete, 'incomplete inventory');
  const candidate = receipt?.candidate ?? {};
  if (receipt) {
    if (before) receipt.paths = [...union(before, files)].filter(file => fileId(before.get(file)) !== fileId(files.get(file))).sort();
    if (receipt.paths?.length === 0) candidate.tree ??= base;
    for (const [snapshot, file] of [[receipt.base, before?.get(mapFile)], [candidate, files.get(mapFile)]])
      if (file?.bytes) snapshot.map = digestOf(file);
  }
  // Init records score findings. A malformed map fails validation before the baseline write.
  if (alternate) regularFile(stateMap, fs.lstatSync(stateMap).isFile());
  const map = parseMap(alternate ? fs.readFileSync(stateMap, 'utf8') : text(files, mapFile), files);
  if (verb === 'stamp') return stampPages(stateMap, files, map.freshness, pages);
  const adoption = !before?.has(mapFile);
  await price(files, map.components);
  const moved = adoption ? undefined : moves(before, files);
  const current = measure(files, map, candidate, repo, Boolean(tree), moved, record);
  const priorMap = adoption ? noMap : parseMap(text(before, mapFile), before, map.components);
  if (before && adoption) {
    assert.equal(git(repo, ['rev-parse', '--is-shallow-repository']).trim(), 'false', 'incomplete target history');
    const walk = (...args) => git(repo, ['-c', 'core.commitGraph=false', 'rev-list', ...args]);
    walk('--objects', '--filter=blob:none', '--missing=error', '--quiet', target);
    assert(!walk('-1', '--full-history', target, '--', mapFile), 'target history contains ' + mapFile);
  }
  if (!adoption) await price(before, priorMap.components);
  const previous = adoption ? new Map() : measure(before, priorMap, receipt.base, repo, true);
  if (!receipt) {
    record('COVERAGE ' + JSON.stringify(candidate.useCoverage) + '\nSCORE ' + JSON.stringify(candidate.totals));
    return atomicWrite(path.join(state, 'score.json'),
      JSON.stringify({ ...candidate.totals, identities: candidate.findings }, null, 2) + '\n');
  }
  if (!before) return;
  receipt.deltas = Object.fromEntries([...union(previous, current)].sort().map(name => {
    const before = previous.get(name) ?? {}, after = current.get(name) ?? {};
    return [name, Object.fromEntries(['total', 'production', 'tests'].map(key => [key, (after[key] ?? 0) - (before[key] ?? 0)]))];
  }));
  let verdict = 'pass';
  const fail = message => { record(message); verdict = 'fail'; };
  const policy = component => component?.budget ?? (component ? 'production:' + component.productionbudget : null);
  const budgets = Object.keys(receipt.deltas).map(name => [name, policy(priorMap.components[name]), policy(map.components[name])])
    .filter(([, old, next]) => old !== next);
  const excess = name => Math.max((previous.get(name)?.tests ?? 0) - (previous.get(name)?.production ?? 0), 0);
  const limit = (name, component) => component?.testexcess ?? excess(name);
  for (const name of current.keys()) {
    const was = limit(name, priorMap.components[name]), next = map.components[name].testexcess;
    if (next > was) budgets.push([name, 'testexcess:' + was, 'testexcess:' + next]);
  }
  const review = adoption ? [] : checkLoosening(priorMap, map, message => fail('LOOSENED ' + message), files, moved);
  assert(!priorMap.ranked || map.ranked, 'missing layer declarations');
  for (const [name, { layer }] of Object.entries(map.components)) {
    const old = priorMap.components[name]?.layer;
    if (old !== layer) budgets.push(['layer:' + name, old ?? null, layer]);
  }
  // Existing policy changes already require review of the whole tree.
  if (priorMap.ranked && !budgets.length) {
    const sources = new Set(moved.values()), changed = new Set(receipt.paths);
    const unmatched = [...new Set(before.keys().filter(file => !files.has(file) && !sources.has(file))
      .map(file => before.get(file).layer).filter(layer => layer !== null))].sort();
    for (const file of union(before, files)) {
      if (sources.has(file)) continue;
      const previous = before.get(moved.get(file) ?? file), candidate = files.get(file);
      const prior = previous ? [previous.layer] : unmatched, next = candidate?.layer ?? null;
      if (candidate && prior.some(layer => layer !== next) ||
          changed.has(file) && [next, ...prior].some(layer => typeof layer === 'string'))
        budgets.push(['layer', file, previous ? prior[0] : prior, next]);
    }
  }
  const changes = budgets.concat(review);
  if (changes.length) {
    const edge = receipt.budget = { parent: target, candidate: head, tree, checker: receipt.checker, changes };
    const tag = 'hull-budget/' + target + '/' + head;
    const note = git(repo, ['tag', '-l', tag, '--format=%(objecttype) %(*objectname) %(contents:subject)']).trim();
    const [, tagged, signature, body] = /^tag (\S+) (\S+) (.+)$/.exec(note) ?? [];
    const prefix = JSON.stringify(edge) + ' ', key = process.env.HULL_REVIEW_KEY;
    if (tree && tagged === head && key && body.startsWith(prefix) && body.slice(prefix.length).trim() &&
      verify(null, Buffer.from(body), key, Buffer.from(signature, 'base64'))) record('Hull-Budget: ' + tag + ' ' + note);
    else {
      if (budgets.length && (!adoption || map.ranked || current.values().some(owner => owner.spare) || budgets.some(([, , next]) => String(next).startsWith('testexcess:'))))
        fail('LOOSENED budget requires signed review');
      for (const [kind, subject, input, glob] of review) {
        if (kind !== 'freshness') fail('LOOSENED ' + subject + ' adds ' + kind + ' ' + glob);
        else fail('LOOSENED drops freshness ' + (input === null ? 'row ' + subject : 'input ' + subject + ' ' + input));
      }
    }
  }
  for (const [name, { production, tests, spare }] of current) {
    const allowed = map.components[name].testexcess ?? excess(name);
    if (tests - production > allowed) fail('REGRESSION test_proportion ' + name + ' ' + allowed + ' -> ' + (tests - production));
    const cap = map.components[name].productionbudget;
    if (cap !== undefined && production > cap) fail('LOOSENED production budget contract ' + name);
    else if (adoption && spare < 0) fail('ADOPTION charge exceeds budget ' + name);
  }
  const manifestChanged = receipt.paths.some(file => file.toLowerCase() === '.gitmodules');
  for (const [file, { gitlink }] of files) if (gitlink && (manifestChanged || !before.get(file)?.gitlink)) fail('LOOSENED gitlink ' + file);
  const mapOnly = receipt.base.map !== candidate.map &&
    !receipt.paths.some(file => file !== mapFile && file !== scoreFile &&
      matches(priorMap.declaredProduction, file) && contentId(before.get(file)) !== contentId(files.get(file)));
  if (mapOnly) for (const [caller, { uses }] of Object.entries(priorMap.components))
    for (const [token, owner] of uses ?? []) if (owner && map.components[caller]?.uses?.get(token) !== owner)
      fail('LOOSENED use binding ' + JSON.stringify([caller, token, owner]));
  for (const [identity, amount] of Object.entries(candidate.findings)) {
    const unmapped = adoption && /^structure\/unmapped_file (.*)$/s.exec(identity);
    const limit = identity.startsWith('structure/upward_import ') || unmapped && !before.has(JSON.parse(unmapped[1])[1]) ? 0 : (receipt.base.findings ?? candidate.findings)[identity] ?? 0;
    if (amount > limit) fail((limit ? 'INCREASED ' : 'NEW ') + identity + ' ' + limit + ' -> ' + amount);
  }
  for (const [category, value] of Object.entries(candidate.totals)) {
    const limit = (receipt.base.totals ?? candidate.totals)[category];
    if (value === null || limit === null) continue;
    if (value > limit) fail('REGRESSION ' + category + ' ' + limit + ' -> ' + value);
    if (mapOnly && value < limit && ['duplicateOwners', 'reachIns', 'components'].includes(category))
      fail('LOOSENED ' + category + ' ' + limit + ' -> ' + value + ' without changing implementation');
  }
  if (!incomplete && candidate.tree && receipt.base.totals?.reachIns !== null && candidate.totals.reachIns !== null) receipt.verdict = verdict;
}
const diagnostic = error => error.stderr?.toString().trim() || error.stdout?.toString().trim() || error.message;
const [verb = 'check', ...tail] = process.argv.slice(2);
const snapshot = () => ({ tree: null, map: null, findings: null, totals: null });
const receipt = verb === 'check' && {
  checker: null, base: snapshot(), candidate: snapshot(), paths: null, deltas: null, verdict: 'unknown', diagnostics: [],
};
const record = receipt ? (...parts) => receipt.diagnostics.push(parts.join(' ').trimEnd()) : console.log;
if (import.meta.filename === fs.realpathSync(process.argv[1])) {
  try { await main(verb, tail, receipt); } catch (error) {
    (receipt ? record : console.error)(diagnostic(error));
    process.exitCode = 1;
  }
  if (receipt) {
    process.exitCode = Number(receipt.verdict !== 'pass');
    console.log(JSON.stringify(receipt));
  }
}
