process.env.BRUH_CONFORMANCE = 42;
console.log(typeof process.env.BRUH_CONFORMANCE, process.env.BRUH_CONFORMANCE, 'BRUH_CONFORMANCE' in process.env);
process.env.BRUH_CONFORMANCE = undefined;
console.log(JSON.stringify(process.env.BRUH_CONFORMANCE));
delete process.env.BRUH_CONFORMANCE;
console.log('BRUH_CONFORMANCE' in process.env, process.env.BRUH_CONFORMANCE);
console.log(Object.keys(process.env).includes('PATH'), typeof process.env.PATH);
try {
  Object.defineProperty(process.env, 'BRUH_ACCESSOR', { get() { return 'x'; } });
} catch (e) {
  console.log(e.code);
}
Object.defineProperty(process.env, 'BRUH_DEFINED', { value: true, configurable: true, writable: true, enumerable: true });
console.log(process.env.BRUH_DEFINED === 'true');
