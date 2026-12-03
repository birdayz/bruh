// Failures as Node reports them: ERR_SYSTEM_ERROR with libuv's code and
// message, argument validation, and priorities a process may not set.
import os from 'node:os';
const show = (f) => {
  try { const v = f(); console.log('ok', v); } catch (e) {
    console.log(e.name, e.code, e.message, JSON.stringify(e.info), e.errno, e.syscall);
  }
};
show(() => os.getPriority(-1));
show(() => os.getPriority(2 ** 31 - 1));
show(() => os.getPriority(3.14));
show(() => os.getPriority('1'));
show(() => os.setPriority(os.getPriority()));
show(() => os.setPriority(0, -20));
show(() => os.setPriority(1, 5));
show(() => os.setPriority(2 ** 31 - 1, 0));
show(() => os.setPriority(0, 20));
show(() => os.userInfo({ get encoding() { throw new Error('xyz'); } }));
