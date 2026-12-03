// The constants binding as os, fs and the deprecated constants module expose it.
import os from 'node:os';
import constants from 'node:constants';
console.log(JSON.stringify(os.constants));
console.log(Object.getPrototypeOf(os.constants.errno) === null, Object.isFrozen(os.constants.signals));
console.log(constants.O_CREAT, constants.SIGKILL, constants.EEXIST, constants.COPYFILE_FICLONE, Object.isFrozen(constants));
try { os.constants.signals.FOOBAR = 1; } catch (e) { console.log(e.name); }
