// URL setters over internalBinding('url').update: the href and ada's
// component offsets after each assignment (see url-parse.mjs).
import { inspect } from 'node:util';

const show = (value) => JSON.stringify(value);
const offsets = (u) => {
  const text = inspect(u, { showHidden: true });
  return text.slice(text.indexOf('URLContext {')).match(/: (\d+)/g).map((m) => m.slice(2)).join(',');
};

const setters = [
  ['protocol', ['https', 'ftp:', 'file', 'foo', 'ht tp', 'HTTPS:x', '']],
  ['username', ['me', 'a b@c', '']],
  ['password', ['s3cr:t', '']],
  ['host', ['example.org:81', 'example.org', '[::2]:5', 'bad host', ':9', 'ü.de:443', '']],
  ['hostname', ['other', 'a:1', 'xn--nxasmq6b', '', '1.2.3.4']],
  ['port', ['8080', '80', '', 'abc', '99999', '12ab']],
  ['pathname', ['/x/y', 'rel', '/a b/%zz/ä', '', '\\back\\slash']],
  ['search', ['?a=1&b=2', 'q', '', '?', 'é ü']],
  ['hash', ['#top', 'frag ment', '', '#']],
  ['href', ['https://new.example/p?q#h', 'not a url']],
];
for (const start of ['http://user:pw@example.com:8000/p/q?s=1#h', 'file:///tmp/x', 'mailto:a@b ?q#f', 'foo://h/p', 'foo:/p']) {
  console.log(start, offsets(new URL(start)));
  for (const [key, values] of setters) {
    const out = [];
    for (const value of values) {
      const u = new URL(start);
      try {
        u[key] = value;
        // `=`: the setter left the URL as it was.
        out.push(u.href === new URL(start).href ? `${show(value)}=` : `${show(value)}>${u.href} ${offsets(u)}`);
      } catch (e) {
        out.push(`${show(value)}>${e.code}`);
      }
    }
    console.log(` ${key}`, out.join(' | '));
  }
}

const u = new URL('http://a/?x=1&y=2');
u.searchParams.append('z', '3 4');
u.searchParams.delete('x');
console.log(u.href, u.search, offsets(u));
u.search = '?k=v';
console.log(show([...u.searchParams]), u.href);
u.hash = 'h';
u.pathname = String.fromCharCode(0xD800);
console.log(u.href, u.toString(), u.toJSON(), String(u));
