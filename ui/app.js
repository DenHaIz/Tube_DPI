// Интерфейс Tube DPI: состояние берётся из Rust раз в секунду (get_state), действия — через invoke.
// Раскладка зависит от размера окна: чем оно больше, тем больше скрытого в листах выходит на экран.
const { invoke } = window.__TAURI__.core

const $ = (id) => document.getElementById(id)
let state = null
let conflicts = []

const CHECKS = [
  { id: 'youtube', title: 'YouTube' },
  { id: 'video', title: 'Видео' },
  { id: 'thumbs', title: 'Превью' },
  { id: 'discord', title: 'Discord' }
]

// Ошибка действия — тем же всплывающим сообщением внизу, что и остальные сообщения.
function toast(text) {
  const el = document.createElement('div')
  el.className = 'notice-toast error'
  el.setAttribute('role', 'status')
  el.textContent = text
  $('notices').appendChild(el)
  setTimeout(() => {
    el.classList.add('out')
    setTimeout(() => el.remove(), 300)
  }, 4000)
}

async function call(cmd, args) {
  try {
    return await invoke(cmd, args)
  } catch (e) {
    toast(String(e))
    throw e
  } finally {
    await refresh()
  }
}

// ---------- Раскладка ----------
// Колонок тем больше, чем шире окно: narrow — одна, medium — ещё стратегии, wide — ещё настройки.
// Затем главная колонка заполняется по важности (стратегии, настройки, журнал) — только тем,
// что помещается целиком: листать главный экран не приходится, пустого места меньше.

const panels = { strategies: $('panel-strategies'), settings: $('panel-settings') }

function place(node, slot) {
  if (node.parentElement !== slot) slot.appendChild(node)
}

// Влезает ли содержимое колонки. slack — запас для того, чего ещё нет на экране: показанное не убирается,
// пока помещается, а новое появляется с запасом — у границы ничего не мигает туда-сюда при изменении окна.
function overflows(col, slack = 0) {
  if (!slack) return col.scrollHeight > col.clientHeight + 1
  // scrollHeight не меньше высоты колонки — запас проверяется на колонке, временно ниже на slack.
  const h = col.clientHeight
  col.style.maxHeight = `${h - slack}px`
  const over = col.scrollHeight > col.clientHeight + 1
  col.style.maxHeight = ''
  return over
}

// Плавный переезд: запомнить места карточек до перестройки и перевезти их на новые. Только сдвиг (transform:
// translate), без масштаба — раньше карточки растягивались вместе с текстом, и он выглядел кривым.
const reduceMotion = matchMedia('(prefers-reduced-motion: reduce)')
const animated = () => [...document.querySelectorAll('.card:not(.hidden), .col > .panel, .slot-card > .panel, #quick .row:not(.hidden)')]

// Ширина колонки — в rem (шрифт растёт с окном): три колонки появляются, только когда каждой хватает места.
// У границ — запас 2rem в обе стороны, чтобы раскладка не переключалась туда-сюда при медленном изменении окна.
const COL = 26
function pickMode(prev) {
  const rem = parseFloat(getComputedStyle(document.documentElement).fontSize) || 16
  const w = window.innerWidth / rem
  const medium = 2 * COL + 3
  const wide = 3 * COL + 4
  const hold = prev ? 2 : 0
  if (w >= wide + (prev === 'wide' ? -hold : hold)) return 'wide'
  if (w >= medium + (prev === 'narrow' ? hold : -hold)) return 'medium'
  return 'narrow'
}

function structure() {
  const where = (el) => el.parentElement?.id || ''
  return [document.body.dataset.layout, where(panels.strategies), where(panels.settings), document.body.dataset.journal,
    [...document.querySelectorAll('.quick-extra')].map((r) => (r.classList.contains('hidden') ? 0 : 1)).join(''), $('quick').classList.contains('hidden')].join('|')
}

let layoutKey = ''
let structureKey = ''
function layout() {
  // Перестройка — с плавным переездом; если раскладка та же, только пересчёт без анимации.
  const items = animated()
  const before = new Map(items.map((el) => [el, el.getBoundingClientRect()]))
  doLayout()
  const key = structure()
  if (key === structureKey) return
  const first = !structureKey
  structureKey = key
  if (first || reduceMotion.matches) return
  for (const el of animated()) {
    const b = el.getBoundingClientRect()
    if (!b.width || el.offsetParent === null) continue
    const a = before.get(el)
    if (!a || !a.width) {
      el.animate([{ opacity: 0, transform: 'translateY(6px)' }, { opacity: 1, transform: 'none' }], { duration: 320, easing: 'cubic-bezier(0.22, 1, 0.36, 1)' })
      continue
    }
    const dx = a.left - b.left
    const dy = a.top - b.top
    if (Math.abs(dx) < 1 && Math.abs(dy) < 1) continue
    el.animate([{ transform: `translate(${dx}px, ${dy}px)` }, { transform: 'none' }], { duration: 420, easing: 'cubic-bezier(0.32, 0.72, 0, 1)' })
  }
}
function doLayout() {
  const body = document.body
  const prev = body.dataset.layout
  const mode = pickMode(prev)
  body.dataset.layout = mode
  const main = $('col-main')
  // Что было на главном экране до пересчёта — ему не нужен запас.
  const had = (node, slot) => slot.contains(node)
  const hadStrategies = had(panels.strategies, $('slot-strategies-main'))
  const hadSettings = had(panels.settings, $('slot-settings-main'))
  const hadJournal = body.dataset.journal === 'card'
  const shownRows = new Set([...document.querySelectorAll('.quick-extra:not(.hidden)')])
  const SLACK = 16

  // Исходное положение.
  place(panels.strategies, mode === 'narrow' ? $('sheet-strategies') : $('col-strategies'))
  place(panels.settings, mode === 'wide' ? $('col-settings') : $('sheet-settings'))
  body.dataset.settings = mode === 'wide' ? 'inline' : ''
  $('journal-card').classList.add('hidden')
  place($('log-wrap'), $('journal-inner'))
  body.dataset.journal = ''
  const extras = [...document.querySelectorAll('.quick-extra')]
  extras.forEach((r) => r.classList.add('hidden'))
  $('quick').classList.toggle('hidden', mode === 'wide')

  // Добор в главную колонку по важности: стратегии (узкое окно), настройки, строки быстрых настроек, журнал.
  if (mode === 'narrow') {
    place(panels.strategies, $('slot-strategies-main'))
    if (overflows(main, hadStrategies ? 0 : SLACK)) place(panels.strategies, $('sheet-strategies'))
  }
  if (mode !== 'wide') {
    body.dataset.settings = 'inline'
    place(panels.settings, $('slot-settings-main'))
    if (overflows(main, hadSettings ? 0 : SLACK)) {
      body.dataset.settings = ''
      place(panels.settings, $('sheet-settings'))
    }
  }
  if (!$('quick').classList.contains('hidden') && body.dataset.settings !== 'inline') {
    for (const r of extras) {
      r.classList.remove('hidden')
      // Не поместилась — следующие (ниже) могут оказаться короче: тему заменит «Проверять обновления».
      if (overflows(main, shownRows.has(r) ? 0 : SLACK)) r.classList.add('hidden')
    }
    // Ни одна строка не поместилась — пустую карточку не показывать (всё есть в настройках).
    if (extras.every((r) => r.classList.contains('hidden'))) $('quick').classList.add('hidden')
  } else {
    $('quick').classList.add('hidden')
  }
  $('journal-card').classList.remove('hidden')
  place($('log-wrap'), $('journal-card'))
  body.dataset.journal = 'card'
  if (overflows(main, hadJournal ? 0 : SLACK)) {
    $('journal-card').classList.add('hidden')
    place($('log-wrap'), $('journal-inner'))
    body.dataset.journal = ''
  }

  // Листы, чьё содержимое уже на экране, закрываются.
  if (!$('sheet-strategies').contains(panels.strategies)) closeSheet($('strategy-sheet'), true)
  if (!$('sheet-settings').contains(panels.settings)) closeSheet($('settings-sheet'), true)
  if (mode === 'wide' && prev !== 'wide') setDisclosure('advanced', true)
  if (body.dataset.journal === 'card' && !hadJournal) refreshLog()
}

// Раскладку пересчитывает изменение окна (каждый кадр, без задержки: иначе на миг видна старая раскладка
// в новом размере, и карточки прыгают) и заметная смена содержимого (включение, проверки, Telegram).
function relayoutIfNeeded(s) {
  const key = [s.settings.enabled, !!s.picking, s.settings.tg_enabled, s.checks.length > 0, conflicts.length].join('|')
  if (key !== layoutKey) {
    layoutKey = key
    layout()
  }
}
let layoutFrame = 0
window.addEventListener('resize', () => {
  if (layoutFrame) return
  layoutFrame = requestAnimationFrame(() => {
    layoutFrame = 0
    layout()
  })
})

// ---------- Листы ----------

function openSheet(id) {
  const el = $(id)
  el.classList.remove('hidden', 'closing')
  el.querySelector('.sheet-close')?.focus()
  refresh()
}

function closeSheet(el, now) {
  if (el.classList.contains('hidden')) return
  if (now) {
    el.classList.add('hidden')
    return
  }
  el.classList.add('closing')
  setTimeout(() => el.classList.add('hidden'), 120)
}

for (const sheet of document.querySelectorAll('.backdrop')) {
  sheet.addEventListener('click', (e) => {
    if (e.target === sheet || e.target.closest('[data-close]')) closeSheet(sheet)
  })
}
document.addEventListener('keydown', (e) => {
  if (e.key === 'Escape') document.querySelectorAll('.backdrop:not(.hidden)').forEach((s) => closeSheet(s))
})

function setDisclosure(id, open) {
  const b = document.querySelector(`.disclosure[data-toggle="${id}"]`)
  b.setAttribute('aria-expanded', String(open))
  $(id).classList.toggle('open', open)
  if (id === 'journal' && open) refreshLog()
}
for (const b of document.querySelectorAll('.disclosure')) {
  b.onclick = () => setDisclosure(b.dataset.toggle, b.getAttribute('aria-expanded') !== 'true')
}

// ---------- Отрисовка ----------

function banner(text, kind, action) {
  const el = document.createElement('div')
  el.className = `banner ${kind || ''}`
  const t = document.createElement('div')
  t.className = 'banner-text'
  t.textContent = text
  el.appendChild(t)
  if (action) {
    const b = document.createElement('button')
    b.className = 'btn'
    b.textContent = action.label
    b.onclick = action.run
    el.appendChild(b)
  }
  return el
}

let bannersKey = ''
function renderBanners() {
  if (!state) return
  showNotice(state.notice)
  const key = [state.engine_ok, conflicts.length, state.game, state.vpn].join('|')
  if (key === bannersKey) return
  bannersKey = key
  const items = []
  if (!state.engine_ok) items.push(banner('Не найден движок — переустановите Tube DPI', 'danger'))
  if (state.vpn) items.push(banner(`Интернет идёт через VPN (${state.vpn}) — обход сейчас не нужен, проверки на паузе`, 'soft warning'))
  if (state.game) items.push(banner(`Игра с античитом (${state.game}): обход работает, стратегия не меняется до закрытия игры`, 'soft'))
  if (conflicts.length) {
    items.push(
      banner('Работает другая программа обхода: ' + conflicts.map((c) => c.name).join(', '), 'warning', {
        label: 'Остановить её',
        run: async () => {
          conflicts = await call('stop_conflicts')
          bannersKey = ''
          renderBanners()
        }
      })
    )
  }
  $('banners').replaceChildren(...items)
}

// Сообщения («Работает: ALT5», «Ни одна стратегия не помогла») всплывают поверх окна сверху и сами
// исчезают: 3 с, предупреждения — 6 с. Раньше это была плашка в окне, и она сдвигала интерфейс.
let shownNotice = ''
function showNotice(text) {
  if (!text || text === shownNotice) return
  shownNotice = text
  const bad = /не |Нет |Нужны|Ни одна|другая|другой|Полностью рабочей нет/.test(text)
  const el = document.createElement('div')
  el.className = `notice-toast${bad ? ' warning' : ''}`
  el.setAttribute('role', 'status')
  el.textContent = text
  el.onclick = () => hide()
  $('notices').appendChild(el)
  let gone = false
  const hide = () => {
    if (gone) return
    gone = true
    el.classList.add('out')
    setTimeout(() => el.remove(), 300)
    invoke('dismiss_notice').catch(() => {})
  }
  setTimeout(hide, bad ? 6000 : 3000)
}

function setSwitch(el, on) {
  el.classList.toggle('on', !!on)
  el.setAttribute('aria-checked', on ? 'true' : 'false')
}

function setSegmented(el, value) {
  for (const b of el.querySelectorAll('button')) {
    const active = b.dataset.v === value
    b.classList.toggle('active', active)
    b.setAttribute('aria-pressed', String(active))
  }
}

function strategyTitle(id) {
  const s = state?.strategies.find((x) => x.id === id)
  return s ? s.title : '—'
}

function setStatus(el, textEl, kind, text) {
  el.className = `main-status ${kind}`
  textEl.textContent = text
}

function applyTheme(look, animate) {
  const root = document.documentElement
  const t = look || 'light'
  if (root.dataset.theme === t) return
  const swap = () => {
    root.classList.add('theme-switching')
    root.dataset.theme = t
    getComputedStyle(root).color
    requestAnimationFrame(() => root.classList.remove('theme-switching'))
  }
  if (animate && document.startViewTransition && !reduceMotion.matches) document.startViewTransition(swap)
  else swap()
}

// Короткая причина для плитки (полная — во всплывающей подсказке и в журнале): длинный текст обрезался.
function shortError(e) {
  const t = (e || '').toLowerCase()
  if (/нет ответа|тайм-аут|timed out|timeout/.test(t)) return 'нет ответа'
  if (/соединени|сброш|оборвал|закрыл|tls|reset/.test(t)) return 'нет связи'
  if (/ответ \d+ б из/.test(t)) return 'медленно'
  const http = t.match(/http \d{3}/)
  if (http) return http[0].toUpperCase()
  return 'не работает'
}

function renderChecks(s, on, picking) {
  const byId = Object.fromEntries(s.checks.map((c) => [c.id, c]))
  const show = (on || picking) && s.checks.length
  const key = show ? JSON.stringify(s.checks.map((c) => [c.id, c.ok, c.ms, c.error])) : ''
  const box = $('checks')
  if (box.dataset.key === key) return
  box.dataset.key = key
  box.replaceChildren(
    ...(show
      ? CHECKS.map((c) => {
          const r = byId[c.id]
          const el = document.createElement('div')
          el.className = `check ${r ? (r.ok ? 'ok' : 'fail') : ''}`
          const name = document.createElement('div')
          name.className = 'check-name'
          name.innerHTML = '<span class="dot"></span>'
          name.append(c.title)
          const info = document.createElement('div')
          info.className = 'check-info'
          info.textContent = r ? (r.ok ? `${r.ms} мс` : shortError(r.error)) : '—'
          if (r && r.ok) info.title = 'Время ответа через обход'
          if (r && !r.ok) info.title = r.error || ''
          el.append(name, info)
          return el
        })
      : [])
  )
}

function renderStrategies(s, picking) {
  const list = $('strategy-list')
  const current = picking ? picking.current : ''
  const key = [s.strategies.map((x) => x.id).join('|'), s.settings.strategy, s.settings.good.join('|'), !!picking, current].join('#')
  if (list.dataset.key === key) return
  list.dataset.key = key
  list.replaceChildren(
    ...s.strategies.map((x) => {
      const b = document.createElement('button')
      b.className = (x.id === s.settings.strategy && !picking ? 'active' : '') + (x.id === current ? ' trying' : '')
      b.disabled = !!picking
      b.innerHTML = '<span class="radio"></span><span class="name"></span>'
      b.querySelector('.name').textContent = x.title
      b.title = x.id
      if (s.settings.good.includes(x.id)) {
        const t = document.createElement('span')
        t.className = 'tag'
        t.title = 'Уже работала'
        b.appendChild(t)
      }
      b.onclick = () => call('select_strategy', { id: x.id })
      return b
    })
  )
}

function renderUpdates(s) {
  $('footer-version').textContent = `Tube DPI ${s.version}`
  $('set-version').textContent = s.version
  const fu = $('footer-update')
  const upd = $('upd-btn')
  if (s.updating) {
    fu.classList.remove('hidden')
    fu.textContent = s.updating
    fu.disabled = true
    upd.textContent = s.updating
    upd.disabled = true
  } else if (s.update) {
    fu.classList.remove('hidden')
    fu.disabled = false
    fu.textContent = s.installed ? `Обновить до ${s.update.version}` : `Скачать ${s.update.version}`
    upd.textContent = fu.textContent
    upd.disabled = false
    upd.classList.add('btn-primary')
  } else {
    fu.classList.add('hidden')
    upd.classList.remove('btn-primary')
    upd.textContent = s.update_checking ? 'Проверка…' : 'Проверить'
    upd.disabled = s.update_checking
  }
}

function render() {
  const s = state
  const on = s.settings.enabled
  const picking = s.picking
  applyTheme(s.look, true)

  renderUpdates(s)
  $('version').textContent = s.version

  // Обход.
  setSwitch($('toggle'), on)
  $('toggle').disabled = !s.engine_ok || !s.elevated
  const name = strategyTitle(s.running ? s.strategy : s.settings.strategy)
  if (picking) {
    setStatus($('status'), $('status-text'), 'busy', picking.total ? `Подбираю: ${picking.index} из ${picking.total} · ${strategyTitle(picking.current)}` : 'Проверяю сеть…')
  } else if (on && s.running) {
    setStatus($('status'), $('status-text'), 'on', `Включено · ${name}`)
  } else if (on) {
    setStatus($('status'), $('status-text'), 'bad', 'Не запущено')
  } else {
    setStatus($('status'), $('status-text'), '', 'Выключено')
  }
  $('progress').classList.toggle('hidden', !picking)
  if (picking && picking.total) $('progress-bar').style.transform = `scaleX(${picking.index / picking.total})`
  $('strategy-name').textContent = strategyTitle(s.settings.strategy)
  $('pick').textContent = picking ? 'Стоп' : 'Подобрать'
  $('pick2').textContent = picking ? 'Остановить подбор' : 'Подобрать автоматически'
  $('pick').disabled = $('pick2').disabled = !s.engine_ok || !s.elevated
  $('check').disabled = s.checking || !!picking || !on
  $('check').textContent = s.checking ? 'Проверка…' : 'Проверить'

  renderChecks(s, on, picking)
  renderStrategies(s, picking)

  // Telegram.
  const tgOn = s.settings.tg_enabled
  setSwitch($('tg'), tgOn)
  if (tgOn && s.tg_running) setStatus($('tg-status'), $('tg-text'), 'on', `Прокси работает · порт ${s.settings.tg_port}`)
  else if (tgOn) setStatus($('tg-status'), $('tg-text'), 'busy', 'Запускаю…')
  else setStatus($('tg-status'), $('tg-text'), '', 'Выключено')
  $('tg-actions').classList.toggle('hidden', !tgOn)

  // Настройки.
  if (document.activeElement !== $('ws')) $('ws').value = s.settings.options.youtube_ws
  setSegmented($('game'), s.settings.options.game_filter)
  setSegmented($('ipset'), s.ipset)
  for (const el of document.querySelectorAll('.theme-seg')) setSegmented(el, s.settings.theme)
  for (const el of document.querySelectorAll('[data-flag]')) {
    const f = el.dataset.flag
    setSwitch(el, f === 'autostart' ? s.autostart : s.settings[f])
  }
  renderBanners()
  relayoutIfNeeded(s)
}

function journalVisible() {
  if (document.body.dataset.journal === 'card') return true
  if (!$('journal').classList.contains('open')) return false
  return !$('sheet-settings').contains(panels.settings) || !$('settings-sheet').classList.contains('hidden')
}

async function refreshLog() {
  const box = $('log')
  const atBottom = box.scrollTop + box.clientHeight >= box.scrollHeight - 8
  const text = (await invoke('get_log')).join('\n') || 'Пока пусто'
  if (box.textContent !== text) {
    box.textContent = text
    if (atBottom) box.scrollTop = box.scrollHeight
  }
}

async function refresh() {
  try {
    state = await invoke('get_state')
    render()
    if (journalVisible()) await refreshLog()
  } catch (e) {
    console.error(e)
  }
}

async function loadConflicts() {
  try {
    conflicts = await invoke('get_conflicts')
  } catch {
    conflicts = []
  }
  renderBanners()
}

// ---------- Действия ----------

$('toggle').onclick = () => call('set_enabled', { on: !state.settings.enabled })
const pickOrStop = () => (state.picking ? call('cancel_pick') : call('auto_pick'))
$('pick').onclick = pickOrStop
$('pick2').onclick = pickOrStop
$('open-strategy').onclick = () => openSheet('strategy-sheet')
$('open-settings').onclick = () => openSheet('settings-sheet')
$('check').onclick = () => {
  state.checking = true
  render()
  call('run_checks')
}

$('tg').onclick = () => call('set_flag', { name: 'telegram', value: !state.settings.tg_enabled })
$('tg-open').onclick = () => call('tg_open')
async function copy(text, ok) {
  try {
    await navigator.clipboard.writeText(text)
    toast(ok)
  } catch {
    toast('Не удалось скопировать')
  }
}
$('tg-copy').onclick = () => copy(state.tg_link, 'Ссылка скопирована')
$('log-copy').onclick = async () => copy((await invoke('get_log')).join('\n'), 'Журнал скопирован')

const options = () => ({ ...state.settings.options })
$('ws').onchange = (e) => call('set_options', { options: { ...options(), youtube_ws: e.target.value } })
for (const b of $('game').querySelectorAll('button')) {
  b.onclick = () => call('set_options', { options: { ...options(), game_filter: b.dataset.v } })
}
for (const b of $('ipset').querySelectorAll('button')) {
  b.onclick = () => call('set_ipset', { mode: b.dataset.v })
}
for (const b of document.querySelectorAll('.theme-seg button')) {
  b.onclick = async () => {
    for (const el of document.querySelectorAll('.theme-seg')) setSegmented(el, b.dataset.v)
    const look = await call('set_theme', { theme: b.dataset.v })
    applyTheme(look, true)
  }
}
for (const el of document.querySelectorAll('[data-flag]')) {
  el.onclick = () => {
    const f = el.dataset.flag
    const cur = f === 'autostart' ? state.autostart : state.settings[f]
    call('set_flag', { name: f, value: !cur })
  }
}
for (const b of document.querySelectorAll('[data-list]')) {
  b.onclick = () => call('open_list', { name: b.dataset.list }).then(() => toast('После правки выберите стратегию заново'))
}
for (const b of document.querySelectorAll('[data-href]')) {
  b.onclick = () => call('open_url', { url: b.dataset.href })
}
const updateAction = async () => {
  if (state.update) return call('install_update')
  await call('check_update')
  if (!state.update) toast('Установлена последняя версия')
}
$('upd-btn').onclick = updateAction
$('footer-update').onclick = updateAction

// Окно скрыто в трей — опрос реже.
let timer = null
function schedule() {
  clearInterval(timer)
  timer = setInterval(refresh, document.hidden ? 5000 : 1000)
}
document.addEventListener('visibilitychange', () => {
  document.body.classList.toggle('idle', document.hidden)
  schedule()
  if (!document.hidden) loadConflicts()
})

layout()
refresh()
schedule()
loadConflicts()
// tasklist и sc query — только пока окно на экране.
setInterval(() => { if (!document.hidden) loadConflicts() }, 30000)
