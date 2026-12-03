"""v2/v4 footage: every window 1082x691 except the minimal home (930x680).

usage:
  python3 capture2.py console lang minimal proxies prism theme close            # Chinese cut  -> footage2/
  CAP_LANG=en python3 capture2.py console lang minimal proxies prism theme close  # English cut -> footage2-en/
  DRY_RUN=1 [CAP_LANG=en] python3 capture2.py <scenes>   # run setup + plan + interactions in real time, write
                                                         # only check stills + info/measure json to /tmp/capture-dry/<lang>/
                                                         # (never touches footage2/ or footage2-en/)

film-v4 (UI of main 2da9a9a / v2.6.1) changes against the v3 script:
  * console: the quick-control rows (.dz-quick-row) are gone; system proxy, rule/global/direct and TUN now sit in the
    top strip (#dz-strip). Targets are measured by id (#dz-sys-toggle, #dz-tun-toggle, [data-mode=...]), so they no
    longer depend on the UI language.
  * proxies: targets are the node *cards* ([data-name=...] in #proxies-list) and the card's name text, not the smallest
    element containing the text (that used to hit the "Auto Select -> Hong Kong ..." line of the Auto Select card).
    The Hong Kong card's name is stored as probe.hk; comp2*.html uses it instead of the hand-typed [888, 135].
  * minimal: the chip is #home-node-name (the node bar moved to the bottom-left of the minimal home in v2.6).
  * lang: the English cut now *ends* on English (v3's English lang shot ended on Chinese and then cut to an English
    minimal home); both cuts keep 14 switches on the same beat.
  * English cut: locale en-US, the demo mock switches to its English dataset (Hong Kong 03 IPLC, Tokyo 01, Split Enhancer).
  * minimal: warm-up 80 s (was 30 s) and no pointer input; with the v2.6 minimal home a 30 s warm-up stalls the renderer
    around frame 50 under virtual time.
"""
import asyncio, json, os, sys, time
import capture as C
from playwright.async_api import async_playwright

LANG = os.environ.get('CAP_LANG', 'zh')
DRY = os.environ.get('DRY_RUN', '0') == '1'
C.W, C.H = 1082, 691
C.LOCALE = 'en-US' if LANG == 'en' else 'zh-CN'
C.OUT = (f'/tmp/capture-dry/{LANG}' if DRY else ('footage2-en' if LANG == 'en' else 'footage2'))
URL = C.URL

# film dataset names (app-overlay/demo/mock-data.js; English names when the page language is English)
N = {
    'zh': {'hk': '🇭🇰 香港 03 IPLC', 'jp': '🇯🇵 日本 东京 01', 'override': '分流增强'},
    'en': {'hk': '🇭🇰 Hong Kong 03 IPLC', 'jp': '🇯🇵 Tokyo 01', 'override': 'Split Enhancer'},
}[LANG]

SYS_SW = '#dz-sys-toggle + .switch-slider'       # console strip (v2.6)
TUN_SW = '#dz-tun-toggle + .switch-slider'
HOME_SYS_SW = '#sys-proxy-toggle + .switch-slider'  # minimal home strip
HOME_TUN_SW = '#tun-proxy-toggle + .switch-slider'


async def probe(fn):
    async with async_playwright() as p:
        b = await p.chromium.launch()
        pg = await b.new_page(viewport={'width': C.W, 'height': C.H}, locale=C.LOCALE)
        await pg.goto(URL); await pg.wait_for_timeout(2500)
        r = await fn(pg)
        await b.close()
        return r


async def to_console(pg):
    await pg.click('[data-nav="settings"]'); await pg.wait_for_timeout(700)
    await pg.click('[data-home-mode="console"]'); await pg.wait_for_timeout(400)
    await pg.click('[data-nav="home"]'); await pg.wait_for_timeout(2500)


async def card_name(pg, name):
    """Centre of the name text on a proxies-page node card (the flag is a separate glyph run)."""
    r = await pg.evaluate("""(n)=>{const card=document.querySelector(`#proxies-list [data-name="${CSS.escape(n)}"]`); if(!card) return null;
      const bare=n.replace(/^\\S+\\s/,''); let best=null,ba=1e12;
      for(const e of card.querySelectorAll('*')){ if(!(e.textContent||'').includes(bare)) continue; const b=e.getBoundingClientRect(); if(b.width<=0) continue;
        const a=b.width*b.height; if(a<ba){ba=a;best=[b.x+b.width/2,b.y+b.height/2,b.width,b.height];} }
      const cb=card.getBoundingClientRect(); return {name:best, card:[cb.x+cb.width/2,cb.y+cb.height/2,cb.width,cb.height]}}""", name)
    if not r or not r['name']:
        raise RuntimeError('no proxy card ' + name)
    return r


async def run_console():
    async def meas(pg):
        await to_console(pg)
        out = {}
        out['sys'] = await C.center(pg, SYS_SW)
        out['tun'] = await C.center(pg, TUN_SW)
        out['test'] = await C.center(pg, '#dz-test-btn')
        out['glob'] = await C.center(pg, '[data-page=console] [data-mode="global"]')
        out['rule'] = await C.center(pg, '[data-page=console] [data-mode="rule"]')
        out['title'] = await pg.evaluate("(()=>{const r=document.getElementById('app-title-icon').getBoundingClientRect();return [r.x,r.y,r.width,r.height]})()")
        out['node'] = await C.center(pg, '#dz-node-name')
        return out
    M = await probe(meas)
    print('console measure', M, flush=True)

    async def setup(pg, cdp):
        await C.transparent(pg, cdp)
        await to_console(pg)

    async def plan(pg, cdp):
        s, tn, te, g, r = M['sys'], M['tun'], M['test'], M['glob'], M['rule']
        # same beats as v3: system proxy 1.4 · latency test 2.6 · global 3.65 · rule 4.5 · TUN 5.55
        return {'mouse': [(0, 600, 520), (0.5, 640, 520), (1.25, s[0], s[1] + 2), (1.7, s[0], s[1] + 2),
                          (2.45, te[0] + 4, te[1] + 3), (2.85, te[0] + 4, te[1] + 3),
                          (3.5, g[0], g[1] + 2), (3.85, g[0], g[1] + 2), (4.35, r[0] + 4, r[1] + 2), (4.7, r[0] + 4, r[1] + 2),
                          (5.4, tn[0], tn[1] + 2), (6.2, tn[0] - 10, tn[1] + 8), (7.2, tn[0] - 60, tn[1] + 40)],
                'clicks': [1.4, 2.6, 3.65, 4.5, 5.55]}
    await C.record('console', 'light', setup, plan, 7.2, warm=60000)
    json.dump(M, open(f'{C.OUT}/console/measure.json', 'w'))


async def run_proxies():
    async def setup(pg, cdp):
        await C.transparent(pg, cdp)
        await pg.click(HOME_SYS_SW); await pg.wait_for_timeout(600)
        await pg.click('[data-nav="proxies"]'); await pg.wait_for_timeout(1500)
        await pg.click('#test-all-btn'); await pg.wait_for_timeout(4500)

    async def plan(pg, cdp):
        jpc = await card_name(pg, N['jp'])
        hkc = await card_name(pg, N['hk'])
        jp, hk = jpc['name'], hkc['name']
        json.dump({'jp': jp[:2], 'hk': hk[:2], 'jp_card': jpc['card'], 'hk_card': hkc['card']}, open('/tmp/px_meas.json', 'w'))
        # v3 path: start near the current node, glide to Tokyo 01, click it (1.6), drift off
        return {'mouse': [(0, hk[0] + 40, hk[1] + 60), (0.3, hk[0] + 40, hk[1] + 60), (1.4, jp[0] + 30, jp[1] + 16), (1.8, jp[0] + 30, jp[1] + 16), (3.8, jp[0] + 70, jp[1] + 90)],
                'clicks': [1.6]}
    C.SYNTH_HOVER = True
    await C.record_rt('proxies', 'light', setup, plan, 3.8)
    C.SYNTH_HOVER = False
    info = json.load(open(f'{C.OUT}/proxies/info.json')); info['probe'] = json.load(open('/tmp/px_meas.json'))
    json.dump(info, open(f'{C.OUT}/proxies/info.json', 'w'))


PROBE_CM = """(()=>{const L=[...document.querySelectorAll('.cm-line')].map(l=>{const r=l.getBoundingClientRect();return [l.textContent,r.x,r.y,r.width,r.height]});
const tip=document.querySelector('.cm-tooltip-autocomplete');const tr=tip?tip.getBoundingClientRect():null;
const ed=document.querySelector('.cm-editor').getBoundingClientRect();
return {lines:L, tip: tr?[tr.x,tr.y,tr.width,tr.height]:null, editor:[ed.x,ed.y,ed.width,ed.height]}})()"""


async def run_prism():
    async def setup(pg, cdp):
        await C.transparent(pg, cdp)
        await pg.click(HOME_SYS_SW); await pg.wait_for_timeout(500)
        await pg.click('[data-nav="subscriptions"]'); await pg.wait_for_timeout(900)
        await pg.click('#open-plugins-btn'); await pg.wait_for_timeout(1200)
        await pg.get_by_text(N['override']).first.click(); await pg.wait_for_timeout(1800)
        await pg.focus('.cm-content'); await pg.wait_for_timeout(300)

    tipbox = {}

    def key(k):
        async def f(pg, cdp):
            await pg.keyboard.press(k)
        return f

    def typ(ch):
        async def f(pg, cdp):
            await pg.keyboard.type(ch)
        return f

    async def snap_tip(pg, cdp):
        tipbox['v'] = await pg.evaluate(PROBE_CM)

    async def plan(pg, cdp):
        m = await pg.evaluate(PROBE_CM)
        ln = m['lines'][4]
        x0, y0 = ln[1] + 330, ln[2] + 60
        acts = [(0.25, key('Control+Home')), (0.4, key('ArrowDown')), (0.45, key('ArrowDown')), (0.5, key('ArrowDown')), (0.55, key('ArrowDown')),
                (1.0, typ('p')), (1.2, typ('r')), (1.4, typ('o')), (1.75, typ('x')), (1.95, typ('y')), (2.4, snap_tip),
                (2.75, key('Enter')), (3.1, typ(':')), (3.35, key('Escape'))]
        return {'mouse': [(0, x0, y0), (4.6, x0 + 30, y0 + 20)], 'clicks': [], 'acts': acts}
    C.SYNTH_HOVER = True
    await C.record_rt('prism', 'light', setup, plan, 4.6, rate=0.018, probe=PROBE_CM)
    C.SYNTH_HOVER = False
    info = json.load(open(f'{C.OUT}/prism/info.json')); info['tip'] = tipbox.get('v')
    json.dump(info, open(f'{C.OUT}/prism/info.json', 'w'))


async def console_with_sys_on(pg, cdp):
    await C.transparent(pg, cdp)
    await to_console(pg)
    await pg.click(SYS_SW); await pg.mouse.move(C.W - 2, C.H - 2); await pg.wait_for_timeout(800)


async def run_theme():
    async def to_dark(pg, cdp):
        await pg.emulate_media(color_scheme='dark')

    async def plan(pg, cdp):
        return {'mouse': [(0, C.W - 2, C.H - 2)], 'acts': [(1.2, to_dark)]}
    await C.record('theme', 'light', console_with_sys_on, plan, 4.0, warm=30000)


async def run_close():
    async def plan(pg, cdp):
        cl = await C.center(pg, '#close-btn')
        return {'mouse': [(0, 860, 300), (0.25, 860, 300), (1.0, cl[0] - 1, cl[1] + 1), (2.2, cl[0] - 1, cl[1] + 1)], 'clicks': [1.3]}
    await C.record('close', 'dark', console_with_sys_on, plan, 2.2, warm=30000)


# 14 switches on the beat; each cut ends on its own language (the next shot is in that language)
LANGS = {'zh': ['en', 'ja', 'ko', 'my', 'vi', 'ru', 'es', 'tr', 'tk', 'sw', 'fa', 'ar', 'ur', 'zh'],
         'en': ['zh', 'ja', 'ko', 'my', 'vi', 'ru', 'es', 'tr', 'tk', 'sw', 'fa', 'ar', 'ur', 'en']}[LANG]
LANG_T0, LANG_DT = 0.45, 60 / 124 / 2


async def run_lang():
    async def setup(pg, cdp):
        await C.transparent(pg, cdp)
        await to_console(pg)
        for sel in (SYS_SW, TUN_SW):
            await pg.click(sel); await pg.wait_for_timeout(700)
        await pg.mouse.move(C.W - 2, C.H - 2); await pg.wait_for_timeout(1500)

    def lang(l):
        async def f(pg, cdp):
            # the same path as picking it in Settings → Appearance → Language
            await pg.evaluate(f"document.querySelector('[data-lang-value={l}]').click()")
        return f

    async def plan(pg, cdp):
        acts = [(LANG_T0 + i * LANG_DT, lang(l)) for i, l in enumerate(LANGS)]
        return {'mouse': [(0, C.W - 2, C.H - 2)], 'clicks': [], 'acts': acts}
    await C.record_rt('lang', 'light', setup, plan, LANG_T0 + len(LANGS) * LANG_DT + 0.6, rate=0.05)


async def run_minimal():
    C.W, C.H = 930, 680   # the minimal home is recorded at 930x680
    async def setup(pg, cdp):
        await C.transparent(pg, cdp)
        await pg.click(HOME_SYS_SW); await pg.wait_for_timeout(700)
        await pg.click(HOME_TUN_SW); await pg.wait_for_timeout(1500)

    async def plan(pg, cdp):
        chip = await pg.evaluate("(()=>{const r=document.getElementById('home-node-name').getBoundingClientRect();return [r.x+r.width/2,r.y+r.height/2,r.width,r.height]})()")
        json.dump({'chip': chip}, open('/tmp/min_meas.json', 'w'))
        return {'mouse': [(0, 700, 560), (3.6, 690, 540)], 'clicks': []}
    # v4: with the v2.6 minimal home the renderer stalls under virtual time a fixed fraction of the way past the warm-up
    # (warm 20 s -> frame ~33, 30 s -> ~50, 60 s -> ~103: "screenshot timeout" x6, then "screenshot failed"), with or
    # without pointer input, TUN toast or the 2da9a9a flag-font change. A longer warm-up (80 s) puts the stall past the
    # shot's 108 frames. No pointer input either: the cursor is not drawn in this shot.
    C.SYNTH_HOVER = True
    try:
        await C.record('minimal', 'light', setup, plan, 3.6, warm=80000)
    finally:
        C.W, C.H = 1082, 691
        C.SYNTH_HOVER = False
    info = json.load(open(f'{C.OUT}/minimal/info.json')); info['probe'] = json.load(open('/tmp/min_meas.json'))
    json.dump(info, open(f'{C.OUT}/minimal/info.json', 'w'))


SC = {'console': run_console, 'proxies': run_proxies, 'prism': run_prism, 'theme': run_theme, 'close': run_close,
      'lang': run_lang, 'minimal': run_minimal}


# ─────────────────────── dry run: same setup/plan/interactions, no footage ───────────────────────
async def dry_record(name, scheme, setup, plan, dur, warm=None, rate=None, probe=None):
    """Real-time replay of a scene: mouse path, clicks and acts at their times; check stills at t=0, after every click/act
    group and at the end, plus page errors/warnings. Writes <OUT>/<name>/check_*.png and a footage-shaped info.json."""
    out = f'{C.OUT}/{name}'
    os.makedirs(out, exist_ok=True)
    async with async_playwright() as p:
        b = await p.chromium.launch()
        ctx = await b.new_context(viewport={'width': C.W, 'height': C.H}, device_scale_factor=1, locale=C.LOCALE, color_scheme=scheme)
        pg = await ctx.new_page()
        errs = []
        pg.on('pageerror', lambda e: errs.append('pageerror ' + str(e)[:200]))
        pg.on('console', lambda m: errs.append(f'{m.type} {m.text[:200]}') if m.type in ('error', 'warning') else None)
        pg.on('dialog', lambda d: (errs.append('dialog ' + d.message[:120]), asyncio.ensure_future(d.dismiss())))
        await pg.goto(URL); await pg.wait_for_timeout(2500)
        await pg.mouse.move(C.W - 2, C.H - 2)
        cdp = await ctx.new_cdp_session(pg)
        if setup:
            await setup(pg, cdp)
        await pg.wait_for_timeout(1500)
        spec = await plan(pg, cdp)
        mouse = spec.get('mouse') or [(0, C.W * 0.62, C.H * 0.86)]
        clicks = sorted(spec.get('clicks', []))
        acts = sorted(spec.get('acts', []), key=lambda a: a[0])
        n = int(round(dur * C.FPS))
        marks = sorted({0.0, dur - 1 / C.FPS} | {round(c + 0.5, 3) for c in clicks} | {round(a[0] + 0.4, 3) for a in acts[::4]})
        path, down, t0 = [], False, time.time()
        for f in range(n):
            t = f / C.FPS
            x, y = C.mouse_at(mouse, t)
            if not C.SYNTH_HOVER:
                await pg.mouse.move(x, y)
            for c in clicks:
                if not down and abs(t - c) < 0.5 / C.FPS:
                    hit = await pg.evaluate("([x,y])=>{const e=document.elementFromPoint(x,y);return e?(e.id?'#'+e.id:'')+'.'+[...e.classList].join('.')+' '+(e.textContent||'').trim().slice(0,24):null}", [x, y])
                    print(f'  click @{c:.2f}s ({x:.0f},{y:.0f}) -> {hit}', flush=True)
                    await pg.evaluate(C.JS_DOWN, [x, y]); down = True; downat = t
            if down and t - downat >= 0.06:
                await pg.evaluate(C.JS_UP, [x, y]); down = False
            while acts and acts[0][0] <= t + 1e-6:
                _, fn = acts.pop(0)
                await fn(pg, cdp)
            target = t0 + t
            if target > time.time():
                await asyncio.sleep(target - time.time())
            if any(abs(t - m) < 0.5 / C.FPS for m in marks):
                await pg.screenshot(path=f'{out}/check_{t:05.2f}.png')
            path.append([round(x, 2), round(y, 2)])
        extra = await pg.evaluate(probe) if probe else {}
        json.dump({'n': n, 'fps': C.FPS, 'w': C.W, 'h': C.H, 'dpr': 1, 'mouse': path, 'clicks': clicks, 'probe': extra, 'dry_run': True}, open(f'{out}/info.json', 'w'))
        seen = []
        for e in errs:
            if e not in seen: seen.append(e)
        print(f'{name}: dry run ok, {len(seen)} distinct page errors/warnings', flush=True)
        for e in seen[:12]:
            print('   ', e, flush=True)
        await b.close()


if DRY:
    async def _rec(name, scheme, setup, plan, dur, warm=60000):
        await dry_record(name, scheme, setup, plan, dur)

    async def _rec_rt(name, scheme, setup, plan, dur, rate=0.05, probe=None):
        await dry_record(name, scheme, setup, plan, dur, probe=probe)
    C.record, C.record_rt = _rec, _rec_rt


if __name__ == '__main__':
    print(f'capture2: lang={LANG} locale={C.LOCALE} out={C.OUT}{" (DRY RUN)" if DRY else ""}', flush=True)
    os.makedirs(C.OUT, exist_ok=True)
    for n in sys.argv[1:]:
        try:
            asyncio.run(SC[n]())
        except Exception as ex:
            import traceback; traceback.print_exc()
            print('FAILED', n, ex, flush=True)
