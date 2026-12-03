// atob and btoa reject input with the DOMException simdutf's error picks.
for (const bad of ['a', 'ab=', 'abcde==', 'abcde=', 'a===', 'abcd=', '=', '\u0100', '\u00ff', 'ab!', 'ab\v']) {
  try { atob(bad); } catch (e) { console.log(JSON.stringify(bad), e.name, e.message); }
}
try { btoa('\u0100'); } catch (e) { console.log(e.name, e.message); }
try { atob(); } catch (e) { console.log(e.code); }
