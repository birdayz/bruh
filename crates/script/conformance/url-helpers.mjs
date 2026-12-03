// node:url helpers over internalBinding('url'): domainToASCII and
// domainToUnicode, url.format(URL), pathToFileURL, fileURLToPath.
import url, { URL as UrlURL, domainToASCII, domainToUnicode, fileURLToPath, pathToFileURL, format } from 'node:url';

const show = (value) => JSON.stringify(value);
const attempt = (label, f) => {
  try {
    console.log(label, show(f()));
  } catch (e) {
    console.log(label, 'throws', show({ name: e.name, message: e.message, code: e.code, input: e.input, base: e.base, keys: Object.keys(e) }));
  }
};

console.log(UrlURL === URL);
for (const domain of ['example.com', 'EXAMPLE.com', 'ü.example', 'xn--tda.example', 'xn--nxasmq6b.com', 'faß.de', 'a b', '', '1.2.3.4', '[::1]', 'XN--nxasmq6b.com', 'a..b', 'a.xn--tda', '0x7f.1', 'ドメイン.テスト', 'a:1']) {
  console.log('domain', show(domain), show(domainToASCII(domain)), show(domainToUnicode(domain)));
}

for (const [u, options] of [
  ['https://a:b@xn--nxasmq6b.com:8080/p?q=1#h', undefined],
  ['https://a:b@xn--nxasmq6b.com:8080/p?q=1#h', { unicode: true }],
  ['https://a:b@xn--nxasmq6b.com:8080/p?q=1#h', { auth: false, fragment: false, search: false }],
  ['http://[::1]/x', { unicode: true }],
  ['file:///x#y', { fragment: false, unicode: true }],
  ['mailto:x?y#z', { search: false }],
]) {
  console.log('format', format(new URL(u), options));
}
console.log(url.format({ protocol: 'http', host: 'a.com', pathname: '/x', query: { a: 1 } }));
console.log(show(url.urlToHttpOptions(new URL('https://u:p@[::1]:8443/x?y'))));

for (const path of ['/tmp/a b/c#d?e%f', '/x/ü/\\/[]^|~', '/', '/a/\t\n\r"', 'rel/path', './x/../y/']) {
  console.log('pathToFileURL', show(path), pathToFileURL(path).href.replace(process.cwd(), '<cwd>'));
}
attempt('windows drive', () => pathToFileURL('C:\\a\\b c', { windows: true }).href);
attempt('windows unc', () => pathToFileURL('\\\\server\\share\\x y', { windows: true }).href);
attempt('bad unc host', () => pathToFileURL('\\\\bad host\\share\\x', { windows: true }).href);
for (const u of ['file:///tmp/a%20b/c', 'file:///x/%C3%BC', new URL('file:///y'), 'file://localhost/z']) {
  attempt(`fileURLToPath ${u}`, () => fileURLToPath(u));
}
attempt('fileURLToPath http', () => fileURLToPath('http://a/'));
attempt('fileURLToPath slash', () => fileURLToPath('file:///a%2Fb'));
attempt('fileURLToPath host', () => fileURLToPath('file://host/a'));
