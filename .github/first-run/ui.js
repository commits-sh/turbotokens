// Prints the app's windows as text, or presses the first button with a given name.
function run(argv) {
  const se = Application('System Events'), bundle = argv[0], press = argv[1];
  const found = se.processes.whose({ bundleIdentifier: bundle })();
  if (!found.length) return 'no process ' + bundle;
  const out = [], p = found[0]; let hit = null;
  const get = f => { try { const v = f(); return v === null || v === undefined || typeof v === 'object' ? '' : String(v); } catch (_) { return ''; } };
  const walk = (e, d) => {
    if (d > 16 || out.length > 500 || hit) return;
    const role = get(() => e.role()), words = [get(() => e.title()), get(() => e.description()), get(() => e.value())].filter(Boolean);
    if (press && /Button|MenuItem/.test(role) && words.some(w => w === press || w.startsWith(press))) { hit = e; return; }
    if (words.length) out.push('  '.repeat(d) + role + ' | ' + words.join(' | '));
    let kids = []; try { kids = e.uiElements(); } catch (_) {}
    for (const k of kids) walk(k, d + 1);
  };
  for (const w of p.windows()) walk(w, 0);
  if (press && !hit) { try { for (const b of p.menuBars()) for (const i of b.menuBarItems()) walk(i, 0); } catch (_) {} }
  if (press) { if (!hit) return 'NOT FOUND: ' + press; hit.click(); return 'pressed ' + press; }
  return out.join('\n') || '(no windows)';
}
