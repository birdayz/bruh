// new URL / URL.parse / URL.canParse over internalBinding('url'): the href,
// origin and ada's component offsets (the URLContext util.inspect shows:
// protocol_end, username_end, host_start, host_end, pathname_start,
// search_start, hash_start, port, scheme_type; 4294967295 is omitted).
import { inspect } from 'node:util';

const show = (value) => JSON.stringify(value);
const offsets = (u) => {
  const text = inspect(u, { showHidden: true });
  return text.slice(text.indexOf('URLContext {')).match(/: (\d+)/g).map((m) => m.slice(2)).join(',');
};

const inputs = [
  ['https://user:pw@例え.jp:8080/a/../b?x=1#h'],
  ['http://u:p@a:1/b?c#d'],
  ['http://user@host/'],
  ['http://:pw@host/'],
  ['http://user:@host/'],
  ['HTTP://EXAMPLE.COM:80/./a/%2e%2E/b'],
  ['https://example.com:443'],
  ['ws://x:81'], ['wss://x/'], ['ftp://x:21/f'], ['ftp://x:22/f'],
  ['file:///etc/passwd'], ['file://host/share/x'], ['file:c:\\foo\\bar'], ['file:///C:/x/../../y'], ['file://localhost/x'],
  ['mailto:someone@example.com?subject=hi'],
  ['data:text/plain,hello world#frag'],
  ['javascript:alert(1)  '],
  ['blob:https://example.com:8443/uuid'], ['blob:ftp://x/y'], ['blob:foo'],
  ['web+demo:/.//not-a-host/'], ['web+demo://h/p'], ['foo://'], ['foo:///x'], ['foo:/x?'], ['foo:x#'], ['foo://u@h:5/'],
  ['http://[::1]:3000/x'], ['http://[2001:db8::1]/'], ['http://192.168.0.1/'], ['http://0x7f.1/'], ['http://4294967295/'],
  ['http://example.com/ä?ö#ü'], ['http://example.com/a b?c d#e f'], ['http://example.com/?q=\'"<>`'],
  ['  http://example.com/\t\n  '], ['http://ex\tam\nple.com/'],
  ['http://xn--nxasmq6b.com/'], ['http://ÉXAMPLE.com/'], ['http://faß.de/'],
  ['?x', 'http://a/b/c'], ['#y', 'http://a/b/c?q'], ['../d', 'http://a/b/c'], ['//other/p', 'https://a/'],
  ['/abs', 'file:///C:/dir/'], ['x', 'mailto:a'], ['', 'http://a/b?c#d'],
  [`http://a/${String.fromCharCode(0xD800)}`], [`http://a/?${String.fromCharCode(0xDC00)}`],
  ['not a url'], ['http://'], ['http://a:99999/'], ['http://[::1/'], ['https://exa mple.com/'], ['http://a%00b/'],
  ['x', 'not a base'], ['', ''], ['http://a/', 'not a base'],
];
for (const [input, base] of inputs) {
  const label = `${show(input)}${base === undefined ? '' : ` ${show(base)}`}`;
  let shown;
  try {
    const u = base === undefined ? new URL(input) : new URL(input, base);
    shown = `${show(u.href)} ${show(u.origin)} ${offsets(u)}`;
  } catch (e) {
    shown = `throws ${show({ name: e.name, message: e.message, code: e.code, input: e.input, base: e.base, keys: Object.keys(e) })}`;
  }
  console.log(label, shown, URL.parse(input, base)?.href === undefined ? 'null' : 'ok', URL.canParse(input, base));
}

const u = new URL('https://user:pw@example.com:8443/p/q?s=1#h');
console.log([u.protocol, u.username, u.password, u.host, u.hostname, u.port, u.pathname, u.search, u.hash].join('|'));
console.log(URL.canParse('x'), URL.canParse('x', 'http://a'), URL.canParse('http://a', undefined), URL.canParse({ toString: () => 'http://b' }));
console.log(URL.parse('x') === null, URL.parse('y', 'http://a/b').href);
try {
  new URL();
} catch (e) {
  console.log(e.code, e.message);
}
