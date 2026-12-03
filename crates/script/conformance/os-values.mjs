// os over the host's libc, /proc and passwd database, printed as what holds
// on any Linux machine (the values themselves are checked against libc in
// realm/os_tests.rs).
import os from 'node:os';
const u = os.userInfo();
const ub = os.userInfo({ encoding: 'utf8' });
console.log(os.hostname().length > 0, os.type(), os.release().length > 0, os.machine() === 'x86_64', os.version().length > 0);
console.log(Object.keys(u).join(), Object.getPrototypeOf(u) === null, typeof u.uid, typeof u.gid, typeof u.shell);
console.log(u.username === ub.username, u.homedir.startsWith('/'), os.tmpdir().startsWith('/'));
console.log(os.totalmem() >= os.freemem(), Number.isInteger(os.totalmem()), os.availableParallelism() <= os.cpus().length);
console.log(os.getPriority() === os.getPriority(0), os.loadavg().every((n) => n >= 0), os.uptime() > 0);
const cpus = os.cpus();
console.log(cpus.every((c) => typeof c.model === 'string' && Number.isInteger(c.speed)
  && Object.keys(c.times).join() === 'user,nice,sys,idle,irq' && Object.values(c.times).every(Number.isInteger)));
console.log(new Set(cpus.map((c) => c.model)).size);
console.log(JSON.stringify(os.networkInterfaces().lo.filter((e) => e.family === 'IPv4')));
const all = Object.values(os.networkInterfaces()).flat();
console.log(all.every((n) => /^([0-9a-f]{2}:){5}[0-9a-f]{2}$/.test(n.mac) && (n.family === 'IPv6') === ('scopeid' in n)));
console.log(`${os.hostname}` === os.hostname(), +os.totalmem === os.totalmem(), `${os.endianness}`);
console.log(typeof process.getuid === 'function' ? [process.getuid() === u.uid, process.getgroups().includes(process.getegid())].join() : 'no ids');
