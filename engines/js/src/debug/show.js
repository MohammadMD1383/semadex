// Values in a browser, in the way Node's `util.inspect` shows them. Loaded before the page's own code.
(() => {
  const short = (s, n) => (s.length > n ? `${s.slice(0, n)}…` : s);
  const quote = s => `'${short(s, 400).replace(/[\\']/g, '\\$&').replace(/\n/g, '\\n')}'`;
  const key = k => (typeof k === 'symbol' ? `[${String(k)}]` : /^[\w$]+$/.test(k) ? k : quote(k));
  const list = (open, items, close) => (items.length ? `${open} ${items.join(', ')} ${close}` : open + close);
  const value = (v, depth, seen) => {
    if (typeof v === 'string') return quote(v);
    if (typeof v === 'function') return `[${/^class\b/.test(Function.prototype.toString.call(v)) ? 'class' : 'Function:'} ${v.name || '(anonymous)'}]`;
    if (typeof v === 'bigint') return `${v}n`;
    if (Object.is(v, -0)) return '-0';
    if (typeof v !== 'object' || v === null) return String(v);
    if (seen.includes(v)) return '[Circular]';
    const sub = x => value(x, depth - 1, [...seen, v]);
    const kind = Object.prototype.toString.call(v).slice(8, -1);
    const name = Object.getPrototypeOf(v)?.constructor?.name;
    if (v === globalThis || kind === 'Window') return '[Window]';
    if (kind === 'Error' || kind === 'DOMException') return String(v);
    if (kind === 'Date') return isNaN(v) ? 'Invalid Date' : v.toISOString();
    if (kind === 'RegExp') return String(v);
    if (typeof v.nodeType === 'number' && typeof v.nodeName === 'string') {
      if (v.nodeType === 1) return short(v.outerHTML, 300);
      return v.nodeType === 3 ? `#text ${quote(v.data)}` : v.nodeName;
    }
    if (v.$$typeof && v.props) {
      const props = Object.keys(v.props).map(k => `${k}={${depth < 0 ? '…' : sub(v.props[k])}}`);
      const of = v.type?.displayName ?? v.type?.name ?? v.type?.render?.name ?? v.type?.type?.name ?? v.type;
      return `<${[String(of), ...props].join(' ')} />`;
    }
    if (depth < 0) return `[${name ?? 'Object'}]`;
    const cut = (all, n, show) => [...all.slice(0, n).map(show), ...(all.length > n ? [`... ${all.length - n} more`] : [])];
    if (Array.isArray(v) || (ArrayBuffer.isView(v) && 'length' in v)) {
      return list(name === 'Array' ? '[' : `${name}(${v.length}) [`, cut(Array.prototype.slice.call(v, 0, 21), 20, sub).map((t, i) => (i === 20 ? `... ${v.length - 20} more` : t)), ']');
    }
    if (kind === 'Map') return list(`Map(${v.size}) {`, cut([...v], 20, ([k, x]) => `${sub(k)} => ${sub(x)}`), '}');
    if (kind === 'Set') return list(`Set(${v.size}) {`, cut([...v], 20, sub), '}');
    if (kind.endsWith('Event') && typeof v.type === 'string') return `${kind} { type: ${quote(v.type)}, target: ${sub(v.target)} }`;
    if (/^(NodeList|HTMLCollection|DOMTokenList|FileList)$/.test(kind)) return list(`${kind}(${v.length}) [`, cut([...v], 20, sub), ']');
    const own = Object.getOwnPropertyDescriptors(v);
    // The browser's own objects keep what they have in getters: `Response { status: 200, ok: true }`.
    if (kind !== 'Object' && !Reflect.ownKeys(own).length) {
      if (/^(Headers|FormData|URLSearchParams)$/.test(kind)) return list(`${kind} {`, cut([...v], 20, ([k, x]) => `${quote(k)} => ${sub(x)}`), '}');
      const proto = Object.getOwnPropertyDescriptors(Object.getPrototypeOf(v));
      const plain = Object.keys(proto).filter(k => proto[k].get && !/^(object|function|undefined)$/.test(typeof v[k]) && v[k] !== '');
      return list(`${kind} {`, cut(plain, 12, k => `${k}: ${sub(v[k])}`), '}');
    }
    const shown = k => `${key(k)}: ${own[k].get ? '[Getter]' : own[k].set ? '[Setter]' : sub(own[k].value)}`;
    const open = name === 'Object' ? '{' : `${name ?? '[Object: null prototype]'} {`;
    return list(open, cut(Reflect.ownKeys(own).filter(k => own[k].enumerable), 40, shown), '}');
  };
  const show = v => {
    try {
      return value(v, 2, []);
    } catch (e) {
      return `(can't be shown: ${e})`;
    }
  };
  Object.defineProperty(globalThis, '__semadex', { value: Object.freeze({ show, leave: () => delete globalThis.__semadex }), configurable: true });
})();
