// Only what is the same on every run of the same machine.
import os from 'node:os';
console.log(os.EOL === '\n', os.platform(), os.type(), os.endianness(), os.arch());
console.log(typeof os.hostname(), typeof os.totalmem(), os.cpus().length > 0, os.availableParallelism() > 0);
console.log(os.constants.signals.SIGTERM, os.constants.errno.ENOENT, os.constants.priority.PRIORITY_LOW);
console.log(os.homedir() === process.env.HOME, os.tmpdir().length > 0, typeof os.userInfo().username);
console.log(os.devNull, typeof os.loadavg()[0], typeof os.uptime());
