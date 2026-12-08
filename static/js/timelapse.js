// timelapse.js - Time-lapse tab: a day of a camera in a minute or so. Made
// each night for the latest finished stretch (when turned on), or now by an
// admin. Admins also get the settings here.

import { t } from './i18n.js';
import { state, api, esc, enc, fmtSize, toast, swHtml, fld, liveSwitch, formBar } from './core.js';

let el = null, data = null, cam = '', day = '', timer = 0;

const today = () => { const d = new Date(); return d.getFullYear() + '-' + String(d.getMonth() + 1).padStart(2, '0') + '-' + String(d.getDate()).padStart(2, '0'); };
const prettyDay = (s) => new Date(s + 'T12:00:00').toLocaleDateString(undefined, { weekday: 'short', month: 'short', day: 'numeric', year: 'numeric' });
// The stretch a camera's clips cover, when it is not the whole calendar day.
const hh = (n) => String(n || 0).padStart(2, '0') + ':00';
const winFor = (name) => (data && data.windows && data.windows[name]) ||
  { from_hour: (data && data.from_hour) || 0, to_hour: (data && data.to_hour) || 0 };
const windowText = (name) => { const w = winFor(name); return (w.from_hour || w.to_hour) ? hh(w.from_hour) + '–' + hh(w.to_hour) : ''; };

async function load() {
  try { data = await api('/api/timelapse'); } catch (e) { el.innerHTML = '<p class="empty">' + esc(e.message) + '</p>'; return; }
  const cams = [...new Set(data.timelapses.map(t => t.camera))];
  const own = state.cams.filter(c => !c.remote).map(c => c.name);
  if (!cam || !(cams.includes(cam) || own.includes(cam))) cam = cams[0] || own[0] || '';
  paintList();
  clearTimeout(timer);
  if (data.timelapses.some(x => x.making)) timer = setTimeout(() => { if (el && el.isConnected && !el.closest('[hidden]')) load(); }, 5000);
}

// Only the list part is redrawn (on the 5 s refresh too), so edits in the settings card survive.
function paintList() {
  const host = el.querySelector('[data-tllist]');
  if (!host) return;
  const all = data.timelapses;
  const camNames = [...new Set(all.map(x => x.camera).concat(state.cams.filter(c => !c.remote).map(c => c.name)))];
  const mine = all.filter(x => x.camera === cam);
  const ready = mine.filter(x => !x.making);
  if (!ready.some(x => x.date === day)) day = ready.length ? ready[0].date : '';
  const cur = ready.find(x => x.date === day);
  let h = '<div class="tl-lapse">';
  if (camNames.length) h += '<div class="searchbar"><label>' + t('timelapse.camera', 'Camera') + ' <select data-cam>' + camNames.map(n => '<option' + (n === cam ? ' selected' : '') + '>' + esc(n) + '</option>').join('') + '</select></label>' +
    (state.isAdmin ? '<label>' + t('timelapse.day', 'Day') + ' <input type="date" data-day value="' + today() + '" max="' + today() + '"></label><button class="btn" data-make>' + t('timelapse.make_now', 'Make now') + '</button>' : '') + '</div>';
  if (!all.length && !data.enabled) {
    h += '<p class="empty">' + (state.isAdmin ? t('timelapse.none_admin', 'No time-lapses yet. Turn them on below, or make one now.') : t('timelapse.none_user', 'No time-lapses yet. An admin can turn them on.')) + '</p>';
  }
  if (mine.length) {
    const win = windowText(cam);
    h += '<div class="chips tl-days">' + mine.map(x => '<button class="chip' + (x.date === day ? ' on' : '') + '" data-d="' + x.date + '"' + (win ? ' title="' + esc(win) + '"' : '') + (x.making ? ' disabled' : '') + '>' + esc(prettyDay(x.date)) + (x.making ? ' ' + t('timelapse.making_dots', '(making…)') : '') + '</button>').join('') + '</div>';
  } else if (cam && (all.length || data.enabled)) {
    h += '<p class="hint">' + t('timelapse.no_timelapse_of', 'No time-lapse of {cam} yet.', { cam: esc(cam) }) + '</p>';
  }
  if (cur) {
    const url = '/api/timelapse/' + enc(cur.slug) + '/' + cur.date;
    h += '<div class="tl-player"><video controls playsinline preload="metadata" src="' + url + '"></video>' +
      '<div class="row"><span class="hint">' + esc(cam) + ' · ' + esc(prettyDay(cur.date)) + (windowText(cam) ? ' · ' + esc(windowText(cam)) : '') + ' · ' + fmtSize(cur.bytes) + '</span><a class="btn" href="' + url + '?download=1" download>' + t('timelapse.download', 'Download') + '</a></div></div>';
  }
  h += '</div>';
  host.innerHTML = h;
  const q = (s) => host.querySelector(s);
  const sel = q('[data-cam]');
  if (sel) sel.onchange = (e) => { cam = e.target.value; day = ''; paintList(); };
  host.querySelectorAll('[data-d]').forEach(b => { b.onclick = () => { day = b.dataset.d; paintList(); }; });
  const mk = q('[data-make]');
  if (mk) mk.onclick = async () => {
    mk.disabled = true;
    try {
      const r = await api('/api/timelapse', { json: { camera: cam, date: q('[data-day]').value || today() } });
      toast(r.started ? t('timelapse.making', 'Making the time-lapse; it takes a minute or two') : t('timelapse.already_being_made', 'Already being made'));
      load();
    } catch (e) { toast(e.message); mk.disabled = false; }
  };
}

// First draw of the tab: the list host and (for admins) the settings card, drawn once.
function start() {
  el.innerHTML = '<div data-tllist></div>' + (state.isAdmin ? '<div data-tlset></div>' : '');
  if (state.isAdmin) settingsCard(el.querySelector('[data-tlset]'));
  load();
}

async function settingsCard(host) {
  let s;
  try { s = (await api('/api/settings')).timelapse; } catch (e) { return; }
  const cams = state.cams.filter(c => !c.remote && c.record !== false).map(c => c.name);
  const all = !s.cameras || !s.cameras.length;
  // Hours covered by one clip: 16 to 8 spans the night (16), 0 to 0 a day (24).
  // The config's shared numbers still fill in a camera without an entry.
  const fromH = s.from_hour || 0, toH = s.to_hour || 0;
  const spanOf = (f, h) => (h < f ? 24 - f + h : h > f ? h - f : 24);
  // A camera's own numbers when it has them, else the shared ones.
  const wOf = (n) => (s.windows && s.windows[n]) || null;
  const num = (n, k, dflt) => { const w = wOf(n); return w && w[k] != null ? w[k] : dflt; };
  const stampOf = (n) => { const w = wOf(n); return w && w.timestamp != null ? !!w.timestamp : !!s.timestamp; };
  // The estimate below is for the shortest stretch any camera uses.
  const spanH = cams.length
    ? Math.min(...cams.map(n => spanOf(num(n, 'from_hour', fromH), num(n, 'to_hour', toH))))
    : spanOf(fromH, toH);
  const rows = cams.map(n => '<div class="tl-cam" data-row="' + esc(n) + '">' +
    '<label class="asys-chk"><input type="checkbox" data-c="' + esc(n) + '"' + (all || s.cameras.includes(n) ? ' checked' : '') + (all ? ' disabled' : '') + '> ' + esc(n) + '</label>' +
    '<label class="tl-w"><span>' + t('timelapse.from_short', 'From') + '</span><input type="number" data-wf min="0" max="23" value="' + num(n, 'from_hour', fromH) + '"></label>' +
    '<label class="tl-w"><span>' + t('timelapse.to_short', 'To') + '</span><input type="number" data-wt min="0" max="23" value="' + num(n, 'to_hour', toH) + '"></label>' +
    '<label class="tl-w"><span>' + t('timelapse.at_short', 'At') + '</span><input type="number" data-wh min="0" max="23" value="' + num(n, 'hour', s.hour) + '"></label>' +
    '<label class="asys-chk"><input type="checkbox" data-ws' + (stampOf(n) ? ' checked' : '') + '> ' + t('timelapse.timestamp_short', 'Timestamp') + '</label>' +
    '</div>').join('');
  host.innerHTML = '<div class="ac-card tl-set"><div class="ac-card-t">' + t('timelapse.settings', 'Time-lapse settings') + '</div>' +
    swHtml('data-en', s.enabled, t('timelapse.make_one_each_night', 'Make one each night (the latest finished stretch)')) +
    '<div class="ac-grid2">' + fld(t('timelapse.length_label', 'Length'), 'data-sec min="10" max="600" value="' + s.seconds + '"', t('timelapse.unit_s', 's')) +
    fld(t('timelapse.keep_for_label', 'Keep for'), 'data-keep min="0" max="3650" value="' + s.keep_days + '"', t('timelapse.days_placeholder', 'days'), t('timelapse.keep_hint', '0 keeps them always')) + '</div>' +
    '<div class="hint">' + t('timelapse.hint_window', 'Each row has its own stretch, time and timestamp: 16 to 8 covers 4pm until 8am the next morning, dated by that morning, and 0 to 0 is the whole calendar day. A timestamp puts the date and time of each picture in the bottom right.') + '</div>' +
    '<div class="hint">' + t('timelapse.hint_day', 'A stretch becomes one picture every {n} s, played at 30 per second. It is made from keyframes, so it takes a minute or two per camera at night.', { n: Math.round(spanH * 3600 / (s.seconds * 30)) }) + '</div>' +
    '<div class="sec">' + t('timelapse.cameras', 'Cameras') + '</div>' + swHtml('data-all', all, t('timelapse.all_that_record', 'All cameras that record')) +
    '<div class="tl-cams" data-camset>' + rows + '</div></div>';
  const q = (x) => host.querySelector(x);
  // Every camera's row, as the admin left it. Rows of cameras not listed now
  // stay as they were.
  const windowsNow = () => {
    const w = Object.assign({}, s.windows || {});
    host.querySelectorAll('[data-row]').forEach(r => {
      const v = (sel, dflt) => { const n = parseInt(r.querySelector(sel).value, 10); return Number.isFinite(n) ? Math.max(0, Math.min(23, n)) : dflt; };
      w[r.dataset.row] = { from_hour: v('[data-wf]', fromH), to_hour: v('[data-wt]', toH), hour: v('[data-wh]', s.hour), timestamp: r.querySelector('[data-ws]').checked };
    });
    return w;
  };
  const body = () => ({
    enabled: q('[data-en]').checked,
    seconds: Math.max(10, Math.min(600, +q('[data-sec]').value || 60)),
    keep_days: Math.max(0, +q('[data-keep]').value || 0),
    cameras: q('[data-all]').checked ? [] : [...host.querySelectorAll('input[data-c]:checked')].map(x => x.dataset.c),
    windows: windowsNow(),
  });
  const put = async (b) => { const r = await api('/api/settings', { json: { timelapse: b } }); if (r && r.error) throw new Error(r.error); s = Object.assign(s, b); };
  // Switches save when flipped (with the other values as last saved); the row numbers and camera ticks use the save bar.
  const saved = () => ({ enabled: s.enabled, seconds: s.seconds, keep_days: s.keep_days, cameras: s.cameras || [], windows: s.windows || {} });
  liveSwitch(q('[data-en]'), (on) => put(Object.assign(saved(), { enabled: on })));
  // On = every camera (an empty list). Off saves the explicit list of all cameras, so the switch
  // always says what the server does; untick cameras afterwards and use the save bar.
  liveSwitch(q('[data-all]'), async (on) => {
    await put(Object.assign(saved(), { cameras: on ? [] : cams.slice() }));
    host.querySelectorAll('input[data-c]').forEach(x => { x.checked = true; x.disabled = on; });
  });
  formBar(host, { save: async () => { await put(body()); load(); } });
}

export const timelapseTab = {
  id: 'timelapse', label: t('timelapse.tab', 'Time-lapse'), order: 65,
  init(e) { el = e; },
  show() { start(); },
  leaveHash: () => '#timelapse',
  hide() { clearTimeout(timer); },
};
