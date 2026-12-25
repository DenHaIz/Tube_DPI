// Интерфейс Tube DPI: состояние опрашивается у Rust (get_state, см. schedule), действия — через invoke.
// Раскладка зависит от размера окна: чем оно больше, тем больше скрытого в листах выходит на экран.
const { invoke } = window.__TAURI__.core

const $ = (id) => document.getElementById(id)
let state = null
let conflicts = []

// Проверки — по сервисам: сразу видно, что не так у YouTube, а что у Discord.
const SERVICES = [
  { id: 'youtube', title: 'YouTube', icon: 'youtube', checks: [['youtube', 'Сайт'], ['video', 'Видео'], ['thumbs', 'Превью']] },
  { id: 'discord', title: 'Discord', icon: 'discord', checks: [['discord', 'Вход'], ['files', 'Файлы'], ['voice', 'Голос']] }
]

// Значок из набора (index.html, .sprite).
function icon(name, cls) {
  const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg')
  svg.setAttribute('class', cls ? `ico ${cls}` : 'ico')
  svg.setAttribute('aria-hidden', 'true')
  const use = document.createElementNS('http://www.w3.org/2000/svg', 'use')
  use.setAttribute('href', `#i-${name}`)
  svg.append(use)
  return svg
}
const setIcon = (svg, name) => {
  const use = svg.querySelector('use')
  if (use.getAttribute('href') !== `#i-${name}`) use.setAttribute('href', `#i-${name}`)
}
// Кнопка со значком: надпись меняется отдельно от него.
function setButton(b, name, text) {
  setIcon(b.querySelector('.ico'), name)
  const span = b.querySelector('span')
  if (span.textContent !== text) span.textContent = text
}
// Прошлый провал ещё в силе (подбор откладывает такие стратегии в конец на сутки).
const failedLately = (s, id) => (s.settings.failed_at[id] || 0) * 1000 > Date.now() - 24 * 3600 * 1000

// Сообщения поверх окна: больше двух сразу не показывается (старое уходит), иначе стопка закрывала бы кнопки.
const MAX_TOASTS = 2
function pushToast(el) {
  const box = $('notices')
  box.appendChild(el)
  const live = [...box.children].filter((t) => !t.classList.contains('out'))
  for (const old of live.slice(0, Math.max(0, live.length - MAX_TOASTS))) {
    if (old.hide) old.hide()
    else {
      old.classList.add('out')
      setTimeout(() => old.remove(), 300)
    }
  }
}

// Ошибка действия — тем же всплывающим сообщением внизу, что и остальные сообщения.
function toast(text) {
  const el = document.createElement('div')
  el.className = 'notice-toast error'
  el.setAttribute('role', 'status')
  el.textContent = text
  pushToast(el)
  setTimeout(() => {
    el.classList.add('out')
    setTimeout(() => el.remove(), 300)
  }, 4000)
}

// Ошибки самого окна — в журнал программы: консоли у пользователя нет. Одна и та же — один раз за сеанс.
const logged = new Set()
function logError(text) {
  if (logged.has(text) || logged.size > 50) return
  logged.add(text)
  invoke('ui_error', { text }).catch(() => {})
}
window.addEventListener('error', (e) => logError(`${e.message} (${(e.filename || '').split('/').pop()}:${e.lineno})`))
window.addEventListener('unhandledrejection', (e) => {
  // Отказ команды уже записан и показан в call().
  if (e.reason instanceof Error) logError(e.reason.message)
})

// Действие. optimistic — сразу показать ожидаемый результат, не дожидаясь службы (переключатель двигается под
// пальцем); не вышло — refresh вернёт как есть. Опрос, начатый до нажатия, уже устарел и не применяется.
let starting = 0
async function call(cmd, args, optimistic) {
  applied = ++asked
  lastJson = ''
  starting++
  if (optimistic) {
    optimistic(state)
    render()
  }
  try {
    return await invoke(cmd, args)
  } catch (e) {
    toast(String(e))
    logError(`${cmd}: ${e}`)
    throw e
  } finally {
    starting--
    lastJson = ''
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

// На сколько пикселей содержимое колонки не помещается (0 — помещается). slack — запас для того, чего ещё нет на
// экране: показанное не убирается, пока помещается, а новое появляется с запасом — у границы ничего не мигает.
const SLACK = 16
// По offsetTop, а не scrollHeight: карточки, которые сейчас едут (transform), его не увеличивают.
function excess(col, slack = 0) {
  const last = [...col.children].findLast((el) => el.offsetHeight)
  if (!last) return 0
  const over = () => Math.max(0, last.offsetTop + last.offsetHeight + 2 - col.clientHeight - 1)
  if (!slack) return over()
  // Последняя карточка может тянуться до низа — запас проверяется на колонке, временно ниже на slack.
  col.style.maxHeight = `${col.clientHeight - slack}px`
  const n = over()
  col.style.maxHeight = ''
  return n
}

const reduceMotion = matchMedia('(prefers-reduced-motion: reduce)')

// Ширина колонки — в rem (шрифт растёт с окном): три колонки появляются, только когда каждой хватает места.
// У границ — запас 2rem в обе стороны, чтобы раскладка не переключалась туда-сюда при медленном изменении окна.
const COL = 26
function pickMode(prev) {
  const w = window.innerWidth / rem()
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

// Плавный переезд: запомнить места карточек до перестройки и перевезти их на новые. Только сдвиг, без масштаба
// (текст не искажается). Выросшая карточка раскрывается вместе с отъездом нижних — они её не накрывают.
const MOVE = { duration: 300, easing: 'cubic-bezier(0.32, 0.72, 0, 1)' }
const moving = new Map()
const animated = () => [...document.querySelectorAll('.col .card:not(.hidden), .col > .panel, .slot-card > .panel, .col .main-card > :not(.hidden), #quick .row:not(.hidden)')]
const boxes = (items) => new Map(items.map((el) => [el, el.getBoundingClientRect()]))
function play(el, frames, options) {
  const a = el.animate(frames, options)
  moving.set(el, a)
  const done = () => { if (moving.get(el) === a) moving.delete(el) }
  a.onfinish = done
  a.oncancel = done
}
function slide(before, still) {
  // Прежний переезд ещё шёл: before снят вместе с ним, а новые места нужны настоящие.
  for (const a of [...moving.values()]) a.cancel()
  const items = animated()
  const after = boxes(items)
  const plan = []
  const fresh = []
  for (const el of items) {
    const b = after.get(el)
    if (!b.width) continue
    const a = before.get(el)
    // Часть карточки едет вместе с ней — двигать только на разницу внутри карточки.
    const card = el.parentElement.closest('.card')
    const ca = card && before.get(card)
    const cb = card && after.get(card)
    if (!a || !a.width) {
      // Новая карточка — целиком (её части отдельно не появляются) и когда соседние уже отъехали.
      if (!card || ca?.width) fresh.push(el)
      continue
    }
    // Окно растягивают: места меняются каждый кадр, переезд отставал бы от них и карточки накрывали бы друг друга.
    if (still) continue
    const dx = a.left - b.left - (ca?.width ? ca.left - cb.left : 0)
    const dy = a.top - b.top - (ca?.width ? ca.top - cb.top : 0)
    const grown = el.classList.contains('card') && Math.abs(a.width - b.width) < 24 ? b.height - a.height : 0
    if (Math.abs(dx) < 1 && Math.abs(dy) < 1 && grown < 1) continue
    const from = { transform: `translate(${dx}px, ${dy}px)` }
    const to = { transform: 'none' }
    if (grown >= 1) {
      const r = getComputedStyle(el).borderRadius
      from.clipPath = `inset(0 0 ${grown}px 0 round ${r})`
      to.clipPath = `inset(0 0 0 0 round ${r})`
    }
    plan.push([el, [from, to], MOVE])
  }
  for (const [el, frames, options] of plan) play(el, frames, options)
  const appear = { duration: 200, delay: plan.length ? 210 : 0, easing: 'ease-out', fill: 'backwards' }
  for (const el of fresh) play(el, [{ opacity: 0, transform: 'translateY(6px)' }, { opacity: 1, transform: 'none' }], appear)
}

let structureKey = ''
let resizing = false
// mutate — изменение страницы, которое сдвигает карточки (плашка, проверки, кнопки Telegram): они переезжают
// плавно с прежних мест, а не прыгают. exact — пересчитать раскладку, даже если она вряд ли изменится.
function layout(mutate, exact) {
  const before = reduceMotion.matches || !structureKey ? null : boxes(animated())
  if (mutate) mutate()
  if (exact || !stillFits()) doLayout(exact)
  const key = structure()
  if (key === structureKey && !mutate) return
  structureKey = key
  if (before) slide(before, resizing)
}

// Прошлый расчёт ещё верен: всё помещается, и места не прибавилось настолько, чтобы вошло что-то ещё. Полный расчёт
// переставляет карточки и дорог (10 мс), а этот — одно измерение: окно растягивается без рывков.
let fit = null
const rem = () => parseFloat(getComputedStyle(document.documentElement).fontSize) || 16
function mainHeight() {
  let h = 0
  for (const el of $('col-main').children) if (el.id !== 'journal-card' && el.offsetHeight) h += el.offsetHeight + 12
  return h
}
function stillFits() {
  const main = $('col-main')
  if (!fit || pickMode(document.body.dataset.layout) !== document.body.dataset.layout || rem() !== fit.rem) return false
  if (excess(main)) return false
  return main.clientHeight - fit.height - (mainHeight() - fit.content) < fit.missing
}

// Что листается: перестановка карточек сбрасывает прокрутку — запомнить и вернуть.
const SCROLLERS = '.col, .sheet > .slot, .strategies, #panel-settings, #log'
function doLayout(exact) {
  const scrolled = [...document.querySelectorAll(SCROLLERS)].filter((e) => e.scrollTop > 0).map((e) => [e, e.scrollTop])
  const log = $('log')
  const logAtBottom = log.scrollHeight > log.clientHeight && log.scrollTop + log.clientHeight >= log.scrollHeight - 8
  try {
    arrange(exact)
  } finally {
    for (const [e, top] of scrolled) if (e.scrollTop !== top) e.scrollTop = top
    if (logAtBottom) log.scrollTop = log.scrollHeight
  }
}
// Высота панелей при этой ширине колонки: заведомо не влезающая не примеряется (это перестановка сотен элементов).
const needs = new Map()
function arrange(exact) {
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
  // Меньше всего не хватило, чтобы вошло что-то ещё (stillFits).
  let missing = Infinity
  const tooBig = (shown) => {
    const over = excess(main, shown ? 0 : SLACK)
    if (over) missing = Math.min(missing, over + (shown ? SLACK : 0))
    return over > 0
  }
  const fitsPanel = (panel, slot, shown) => {
    const size = `${main.clientWidth}|${rem()}`
    const known = needs.get(panel)
    if (!exact && !shown && known?.size === size) {
      const over = mainHeight() + known.height - main.clientHeight
      if (over > 40) {
        missing = Math.min(missing, over)
        return false
      }
    }
    place(panel, slot)
    needs.set(panel, { size, height: panel.offsetHeight })
    return !tooBig(shown)
  }

  // Исходное положение.
  place(panels.strategies, mode === 'narrow' ? $('sheet-strategies') : $('col-strategies'))
  place(panels.settings, mode === 'wide' ? $('col-settings') : $('sheet-settings'))
  body.dataset.settings = mode === 'wide' ? 'inline' : ''
  $('journal-card').classList.add('hidden')
  place($('log-wrap'), $('journal-inner'))
  body.dataset.journal = ''
  const extras = [...document.querySelectorAll('.quick-extra')]
  extras.forEach((r) => r.classList.add('hidden'))
  $('quick').classList.add('hidden')

  // Даже самое нужное не помещается (низкое окно, плашки) — отступы меньше, чтобы не появлялась полоса прокрутки.
  body.classList.remove('tight')
  body.classList.toggle('tight', tooBig(true))
  $('quick').classList.toggle('hidden', mode === 'wide')

  // Добор в главную колонку по важности: стратегии (узкое окно), настройки, строки быстрых настроек, журнал.
  if (mode === 'narrow') {
    if (!fitsPanel(panels.strategies, $('slot-strategies-main'), hadStrategies)) place(panels.strategies, $('sheet-strategies'))
  }
  if (mode !== 'wide') {
    body.dataset.settings = 'inline'
    if (!fitsPanel(panels.settings, $('slot-settings-main'), hadSettings)) {
      body.dataset.settings = ''
      place(panels.settings, $('sheet-settings'))
    }
  }
  if (!$('quick').classList.contains('hidden') && body.dataset.settings !== 'inline') {
    for (const r of extras) {
      r.classList.remove('hidden')
      // Не поместилась — следующие (ниже) могут оказаться короче: тему заменит «Проверять обновления».
      if (tooBig(shownRows.has(r))) r.classList.add('hidden')
    }
    // Ни одна строка не поместилась — пустую карточку не показывать (всё есть в настройках).
    if (extras.every((r) => r.classList.contains('hidden'))) $('quick').classList.add('hidden')
  } else {
    $('quick').classList.add('hidden')
  }
  $('journal-card').classList.remove('hidden')
  place($('log-wrap'), $('journal-card'))
  body.dataset.journal = 'card'
  if (tooBig(hadJournal)) {
    $('journal-card').classList.add('hidden')
    place($('log-wrap'), $('journal-inner'))
    body.dataset.journal = ''
  }

  // Листы, чьё содержимое уже на экране, закрываются.
  if (!$('sheet-strategies').contains(panels.strategies)) closeSheet($('strategy-sheet'), true)
  if (!$('sheet-settings').contains(panels.settings)) closeSheet($('settings-sheet'), true)
  syncSheetFlag()
  // Журнал вышел на главный экран — его вкладки в настройках нет.
  if (body.dataset.journal === 'card' && tab === 'journal') openTab('general')
  if (body.dataset.journal === 'card' && !hadJournal) refreshLog()
  // Полоса прокрутки — только когда правда не помещается: переезд карточек её не вызывает.
  main.classList.toggle('scrolls', excess(main) > 0)
  fit = { rem: rem(), height: main.clientHeight, content: mainHeight(), missing }
}

// Раскладку пересчитывает изменение окна (в том же кадре, без задержки: иначе на миг видна старая раскладка в новом
// размере) и заметная смена содержимого (render). Точный расчёт — когда размер перестал меняться.
let layoutFrame = 0
let layoutLater = 0
window.addEventListener('resize', () => {
  clearTimeout(layoutLater)
  resizing = true
  layoutLater = setTimeout(() => {
    resizing = false
    layout(null, true)
  }, 160)
  if (layoutFrame) return
  layoutFrame = requestAnimationFrame(() => {
    layoutFrame = 0
    layout()
  })
})

// ---------- Листы ----------

// Открыт только один лист: новый сразу закрывает остальные. Пока лист открыт, сообщения уходят наверх
// (body.sheet-open), чтобы не закрывать кнопки внизу листа.
function syncSheetFlag() {
  document.body.classList.toggle('sheet-open', !!document.querySelector('.backdrop:not(.hidden):not(.closing)'))
}

function openSheet(id) {
  const el = $(id)
  for (const other of document.querySelectorAll('.backdrop')) if (other !== el) closeSheet(other, true)
  clearTimeout(el.closeTimer)
  el.classList.remove('hidden', 'closing')
  syncSheetFlag()
  el.querySelector('.sheet-close')?.focus()
  refresh()
}

function closeSheet(el, now) {
  clearTimeout(el.closeTimer)
  if (el.classList.contains('hidden')) return
  if (now) {
    el.classList.remove('closing')
    el.classList.add('hidden')
    syncSheetFlag()
    return
  }
  el.classList.add('closing')
  syncSheetFlag()
  // Скрыть, когда лист доехал вниз (slide-out в style.css — 0.26 с), а не на середине пути;
  // повторное открытие до этого момента таймер отменяет.
  el.closeTimer = setTimeout(() => {
    el.classList.remove('closing')
    el.classList.add('hidden')
    syncSheetFlag()
  }, 260)
}

for (const sheet of document.querySelectorAll('.backdrop')) {
  sheet.addEventListener('click', (e) => {
    if (e.target === sheet || e.target.closest('[data-close]')) closeSheet(sheet)
  })
}
document.addEventListener('keydown', (e) => {
  if (e.key === 'Escape') document.querySelectorAll('.backdrop:not(.hidden)').forEach((s) => closeSheet(s))
})

// ---------- Вкладки настроек ----------

let tab = 'general'
function openTab(id) {
  tab = id
  for (const b of document.querySelectorAll('.tab')) {
    const on = b.dataset.tab === id
    b.classList.toggle('active', on)
    b.setAttribute('aria-selected', String(on))
    b.tabIndex = on ? 0 : -1
  }
  for (const p of document.querySelectorAll('.tab-page')) p.classList.toggle('active', p.id === `page-${id}`)
  if (id === 'journal') refreshLog()
}
for (const b of document.querySelectorAll('.tab')) {
  // По нажатию, а не по отпусканию: страница готова заранее и открывается в том же кадре.
  b.onpointerdown = () => openTab(b.dataset.tab)
  b.onclick = () => openTab(b.dataset.tab)
  b.onkeydown = (e) => {
    const step = { ArrowRight: 1, ArrowLeft: -1 }[e.key]
    if (!step) return
    const all = [...document.querySelectorAll('.tab')].filter((x) => x.offsetParent)
    const next = all[(all.indexOf(b) + step + all.length) % all.length]
    openTab(next.dataset.tab)
    next.focus()
  }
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

function renderBanners() {
  const box = $('banners')
  const key = bannersKey(state)
  if (box.dataset.key === key) return
  box.dataset.key = key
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
          render()
        }
      })
    )
  }
  // Плашки, которые уже на экране, остаются: не проигрывают появление заново.
  const old = new Map([...box.children].map((el) => [el.className + '|' + el.textContent, el]))
  box.replaceChildren(
    ...items.map((el) => {
      const same = old.get(el.className + '|' + el.textContent)
      if (!same) return el
      const b = el.querySelector('button')
      if (b) same.querySelector('button').onclick = b.onclick
      return same
    })
  )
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
  let gone = false
  const hide = () => {
    if (gone) return
    gone = true
    el.classList.add('out')
    setTimeout(() => el.remove(), 300)
    invoke('dismiss_notice').catch(() => {})
  }
  el.hide = hide
  pushToast(el)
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

// Строка состояния — в одну строку с многоточием (высота карточки не меняется); полный текст — в подсказке.
function setStatus(el, textEl, kind, text) {
  el.className = `main-status ${kind}`
  textEl.textContent = text
  el.title = text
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
  if (animate && document.startViewTransition && !reduceMotion.matches) {
    // Тему сменили ещё раз, пока шёл переход, — прежний обрывается, это не ошибка.
    const t = document.startViewTransition(swap)
    t.ready.catch(() => {})
    t.finished.catch(() => {})
  }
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

// Состояние проверки: значок, цвет и короткая надпись (полная — в подсказке).
function checkState(r) {
  if (!r) return { kind: '', icon: 'wait', text: '—', tip: '' }
  if (r.error === 'не проверялось') return { kind: '', icon: 'wait', text: '—', tip: 'Не проверялось: YouTube не открылся' }
  if (!r.ok) return { kind: 'bad', icon: 'bad', text: shortError(r.error), tip: r.error || '' }
  if (r.warn) return { kind: 'warn', icon: 'warn', text: 'частично', tip: r.warn }
  return { kind: 'ok', icon: 'ok', text: `${r.ms} мс`, tip: 'Время ответа через обход' }
}

// Две карточки сервисов стоят на месте, пока обход включён или идёт подбор (до первых результатов — «—»): приход
// результатов не меняет высоту, строки обновляются на месте.
function renderChecks(s, on, picking) {
  const byId = Object.fromEntries(s.checks.map((c) => [c.id, c]))
  const box = $('checks')
  if (!on && !picking) {
    if (box.childElementCount) box.replaceChildren()
    box.dataset.key = ''
    return
  }
  if (box.childElementCount !== SERVICES.length) {
    box.replaceChildren(
      ...SERVICES.map((v) => {
        const el = document.createElement('div')
        el.className = 'service'
        el.dataset.id = v.id
        const head = document.createElement('div')
        head.className = 'service-head'
        head.append(icon(v.icon), v.title)
        el.append(
          head,
          ...v.checks.map(([id, title]) => {
            const row = document.createElement('div')
            row.className = 'check'
            row.dataset.id = id
            const name = document.createElement('span')
            name.className = 'check-name'
            name.textContent = title
            const info = document.createElement('span')
            info.className = 'check-info'
            row.append(icon('wait'), name, info)
            return row
          })
        )
        return el
      })
    )
    box.dataset.key = ''
  }
  const key = JSON.stringify(s.checks.map((c) => [c.id, c.ok, c.ms, c.error, c.warn]))
  if (box.dataset.key === key) return
  box.dataset.key = key
  for (const row of box.querySelectorAll('.check')) {
    const st = checkState(byId[row.dataset.id])
    row.className = `check ${st.kind}`
    row.title = st.tip
    setIcon(row.querySelector('.ico'), st.icon)
    row.querySelector('.check-info').textContent = st.text
  }
}

const capital = (t) => t[0].toUpperCase() + t.slice(1)

// Главное, что не так, — одной фразой и с одной кнопкой. Порядок — по важности.
function findProblem(s, on, picking) {
  if (!on || picking || s.vpn || !s.running || !s.checks.length) return null
  const c = Object.fromEntries(s.checks.map((x) => [x.id, x]))
  const bad = (id) => c[id] && !c[id].ok && c[id].error !== 'не проверялось'
  const fix = { label: 'Исправить', run: () => call('fix_now') }
  const other = { label: 'Подобрать', run: () => call('auto_pick') }
  if (bad('youtube')) return { title: 'YouTube не открывается', sub: 'Поможет другая стратегия', ...fix }
  if (bad('discord')) return { title: 'Discord не подключается', sub: 'Поможет другая стратегия', ...fix }
  if (bad('video')) return { title: 'Видео не грузится', sub: 'Поможет другой обход для видео', ...fix }
  if (bad('files')) return { title: 'Картинки в Discord не грузятся', sub: 'Поможет другая стратегия', ...fix }
  if (bad('thumbs')) return { title: 'Превью YouTube не грузятся', sub: 'Поможет другая стратегия', ...fix }
  if (c.video?.warn) return { title: 'Часть видео может подвисать', sub: 'Поможет другой обход для видео', ...fix }
  if (c.youtube?.warn) return { title: 'YouTube открывается не сразу', sub: 'Другая стратегия может подойти лучше', ...other }
  if (c.discord?.warn || c.files?.warn) return { title: 'Discord работает не полностью', sub: capital(c.files?.warn || c.discord.warn), ...other }
  if (c.voice?.warn) return { title: 'Голос в Discord может не работать', sub: 'На работе это бывает из-за запретов в самой сети', ...other }
  return null
}

function renderProblem(p) {
  $('finding').classList.toggle('hidden', !p)
  if (!p) return
  $('finding-title').textContent = p.title
  $('finding-sub').textContent = p.sub
  $('finding-btn').textContent = p.label
  $('finding-btn').onclick = p.run
}

// Стратегии — по группам: работавшие в этой сети сверху, неподошедшие за сутки внизу.
function renderStrategies(s, picking) {
  const list = $('strategy-list')
  const current = picking ? picking.current : ''
  const proven = (id) => (s.settings.trust[id]?.ok || 0) >= 10
  const group = (x) => (failedLately(s, x.id) ? 2 : s.settings.good.includes(x.id) ? 0 : 1)
  const key = [s.strategies.map((x) => x.id + group(x) + proven(x.id)).join('|'), s.settings.strategy, !!picking, current].join('#')
  if (list.dataset.key === key) return
  list.dataset.key = key
  const names = ['Работали здесь', 'Остальные', 'Недавно не подошли']
  const groups = [0, 1, 2].map((g) => s.strategies.filter((x) => group(x) === g))
  if (!groups[0].length && !groups[2].length) names[1] = ''
  list.replaceChildren(
    ...groups.flatMap((items, g) => {
      if (!items.length) return []
      const box = document.createElement('div')
      box.className = 'list'
      for (const x of items) {
        const b = document.createElement('button')
        b.className = (x.id === s.settings.strategy && !picking ? 'active' : '') + (x.id === current ? ' trying' : '')
        b.disabled = !!picking
        b.innerHTML = '<span class="radio"></span><span class="name"></span>'
        b.querySelector('.name').textContent = x.title
        b.title = x.id
        if (proven(x.id)) {
          b.append(icon('proven', 'proven'))
          b.title = 'Проверена временем: автосмена не трогает её без веской причины'
        }
        b.onclick = () => call('select_strategy', { id: x.id })
        box.append(b)
      }
      if (!names[g]) return [box]
      const head = document.createElement('div')
      head.className = 'list-head'
      head.textContent = names[g]
      return [head, box]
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
    fu.textContent = `Обновить до ${s.update.version}`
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

// Смена того, что меняет высоту карточек, — с плавным переездом (layout), остальное — на месте.
const bannersKey = (s) => [s.engine_ok, conflicts.map((c) => c.name).join(','), s.game, s.vpn].join('|')
let layoutKey = ''
function render() {
  const s = state
  if (!s) return
  const problem = findProblem(s, s.settings.enabled, s.picking)
  const key = [s.settings.enabled, !!s.picking, s.settings.tg_enabled, !!s.settings.strategy, !!problem, bannersKey(s)].join('|')
  if (key === layoutKey) {
    paint(s, problem)
    if (!stillFits()) layout()
  } else {
    layoutKey = key
    layout(() => paint(s, problem))
  }
  if (document.body.classList.contains('boot')) {
    // Первое состояние получено — показать окно сразу готовым, без «Выключено» на миг. Через секунду карточки
    // больше не проигрывают появление (style.css, body.intro).
    document.body.classList.replace('boot', 'intro')
    setTimeout(() => document.body.classList.remove('intro'), 1200)
  }
}

let stoppedSince = 0
function paint(s, problem) {
  const on = s.settings.enabled
  const picking = s.picking
  applyTheme(s.look, true)

  renderUpdates(s)

  // Обход.
  // Подбор сам включит обход — переключатель уже «включён», нажатие остановит подбор и выключит.
  setSwitch($('toggle'), on || !!picking)
  $('toggle').disabled = !s.engine_ok || !s.elevated
  const name = strategyTitle(s.running ? s.strategy : s.settings.strategy)
  if (picking) {
    setStatus($('status'), $('status-text'), 'busy', picking.fixing ? `Восстанавливаю: ${strategyTitle(picking.current)}` : picking.total ? `Подбираю: ${picking.index} из ${picking.total} · ${strategyTitle(picking.current)}` : 'Проверяю сеть…')
  } else if (on && s.running) {
    setStatus($('status'), $('status-text'), 'on', `Включено · ${name}`)
  } else if (on && notRunning(s)) {
    setStatus($('status'), $('status-text'), 'bad', 'Не запущено')
  } else if (on) {
    setStatus($('status'), $('status-text'), 'busy', 'Запускаю…')
  } else {
    setStatus($('status'), $('status-text'), '', 'Выключено')
  }
  $('progress').classList.toggle('hidden', !picking)
  if (picking && picking.total) $('progress-bar').style.transform = `scaleX(${picking.index / picking.total})`
  $('strategy-name').textContent = strategyTitle(s.settings.strategy)
  setButton($('pick'), picking ? 'stop' : 'wand', picking ? 'Стоп' : 'Подобрать')
  setButton($('pick2'), picking ? 'stop' : 'wand', picking ? 'Остановить подбор' : 'Подобрать автоматически')
  $('pick').disabled = $('pick2').disabled = !s.engine_ok || !s.elevated
  $('check').disabled = s.checking || !!picking || !on
  setButton($('check'), 'refresh', s.checking ? 'Проверка…' : 'Проверить')
  $('check').classList.toggle('spin', !!s.checking)
  $('steps').classList.toggle('hidden', on || !!picking || !!s.settings.strategy)

  renderChecks(s, on, picking)
  renderProblem(problem)
  renderStrategies(s, picking)

  // Telegram.
  const tgOn = s.settings.tg_enabled
  setSwitch($('tg'), tgOn)
  if (tgOn && s.tg_running && s.tg_link_state === 'fail') setStatus($('tg-status'), $('tg-text'), 'bad', 'Нет связи с Telegram, пробую снова')
  else if (tgOn && s.tg_running) setStatus($('tg-status'), $('tg-text'), 'on', s.tg_link_state === 'cloudflare' ? 'Работает через Cloudflare' : `Прокси работает · порт ${s.settings.tg_port}`)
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
  setSwitch($('game-switch'), s.settings.options.game_switch !== false)
  showNotice(s.notice)
  renderBanners()
}

// Запуск и смена стратегии занимают секунду-две — «Не запущено» только если дольше.
function notRunning(s) {
  if (!s.settings.enabled || s.running) stoppedSince = 0
  else stoppedSince ||= Date.now()
  return !!stoppedSince && !starting && Date.now() - stoppedSince > 4000
}

function journalVisible() {
  if (document.body.dataset.journal === 'card') return true
  if (tab !== 'journal') return false
  return !$('sheet-settings').contains(panels.settings) || !$('settings-sheet').classList.contains('hidden')
}

// Журнал — последние строки этого запуска; ошибки — сводка за 14 дней, свежие сверху.
let logView = 'all'
const logLines = async () => (await invoke(logView === 'all' ? 'get_log' : 'get_problems')).join('\n')
async function refreshLog() {
  const box = $('log')
  const view = logView
  const atBottom = box.scrollTop + box.clientHeight >= box.scrollHeight - 8
  const text = (await logLines()) || (view === 'all' ? 'Пока пусто' : 'Ошибок не было')
  if (view !== logView || box.textContent === text) return
  box.textContent = text
  if (view === 'all' && atBottom) box.scrollTop = box.scrollHeight
}
setSegmented($('log-view'), logView)
for (const b of $('log-view').querySelectorAll('button')) {
  b.onclick = async () => {
    logView = b.dataset.v
    setSegmented($('log-view'), logView)
    await refreshLog()
    $('log').scrollTop = logView === 'all' ? $('log').scrollHeight : 0
  }
}

// asked — номер последнего опроса, applied — последнего показанного: ответ, обогнанный более новым, не применяется.
// То же состояние второй раз не рисуется.
let asked = 0
let applied = 0
let lastJson = ''
async function refresh() {
  const n = ++asked
  try {
    const next = await invoke('get_state')
    if (n < applied) return
    applied = n
    const json = JSON.stringify(next)
    const waiting = next.settings.enabled && !next.running
    if (json !== lastJson || waiting) {
      lastJson = json
      state = next
      if (!waiting) stoppedSince = 0
      render()
    }
    if (journalVisible()) await refreshLog()
  } catch (e) {
    document.body.classList.remove('boot')
    logError(`обновление окна: ${e}`)
  }
}

async function loadConflicts() {
  try {
    conflicts = await invoke('get_conflicts')
  } catch {
    conflicts = []
  }
  render()
}

// ---------- Действия ----------

$('toggle').onclick = () => {
  const on = !(state.settings.enabled || state.picking)
  call('set_enabled', { on }, (s) => {
    s.settings.enabled = on
    if (!on) s.picking = null
  })
}
const pickOrStop = () => (state.picking ? call('cancel_pick') : call('auto_pick'))
$('pick').onclick = pickOrStop
$('pick2').onclick = pickOrStop
$('open-strategy').onclick = () => openSheet('strategy-sheet')
$('open-settings').onclick = () => openSheet('settings-sheet')
$('check').onclick = () => call('run_checks', undefined, (s) => { s.checking = true })

$('tg').onclick = () => {
  const value = !state.settings.tg_enabled
  call('set_flag', { name: 'telegram', value }, (s) => { s.settings.tg_enabled = value })
}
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
$('log-copy').onclick = async () => copy(await logLines(), logView === 'all' ? 'Журнал скопирован' : 'Ошибки скопированы')
$('log-folder').onclick = () => call('open_journal')
$('report').onclick = async () => {
  const b = $('report')
  b.disabled = true
  try {
    const [, text] = await invoke('make_report')
    let copied = true
    try {
      await navigator.clipboard.writeText(text)
    } catch {
      copied = false
    }
    toast(copied ? 'Отчёт сохранён на рабочем столе и скопирован' : 'Отчёт сохранён на рабочем столе')
  } catch (e) {
    toast('Не удалось сохранить отчёт: ' + e)
  } finally {
    b.disabled = false
  }
}

const setOptions = (change) => {
  const options = { ...state.settings.options, ...change }
  return call('set_options', { options }, (s) => { s.settings.options = options })
}
$('ws').onchange = (e) => setOptions({ youtube_ws: e.target.value })
// Пока список открыт, его значение не трогается (paint) — потом сверить.
$('ws').onblur = () => { lastJson = '' }
for (const b of $('game').querySelectorAll('button')) {
  b.onclick = () => setOptions({ game_filter: b.dataset.v })
}
for (const b of $('ipset').querySelectorAll('button')) {
  b.onclick = () => call('set_ipset', { mode: b.dataset.v }, (s) => { s.ipset = b.dataset.v })
}
for (const b of document.querySelectorAll('.theme-seg button')) {
  b.onclick = async () => {
    for (const el of document.querySelectorAll('.theme-seg')) setSegmented(el, b.dataset.v)
    const look = await call('set_theme', { theme: b.dataset.v })
    applyTheme(look, true)
  }
}
$('game-switch').onclick = () => setOptions({ game_switch: state.settings.options.game_switch === false })
for (const el of document.querySelectorAll('[data-flag]')) {
  el.onclick = () => {
    const f = el.dataset.flag
    const value = !(f === 'autostart' ? state.autostart : state.settings[f])
    call('set_flag', { name: f, value }, (s) => {
      if (f === 'autostart') s.autostart = value
      else s.settings[f] = value
    })
  }
}
for (const b of document.querySelectorAll('[data-list]')) {
  b.onclick = () => call('open_list', { name: b.dataset.list })
}
$('lists-apply').onclick = () => call('apply_lists').then(() => toast('Списки применены'))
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

// Опрос: пока что-то идёт — чаще, в покое — реже; свёрнутое окно не опрашивает вовсе.
let timer = 0
async function poll() {
  clearTimeout(timer)
  if (document.hidden) return
  await refresh()
  clearTimeout(timer)
  if (document.hidden) return
  const s = state
  const busy = !s || starting || s.picking || s.checking || s.updating || s.update_checking || (s.settings.enabled && !s.running) || (s.settings.tg_enabled && !s.tg_running)
  timer = setTimeout(poll, busy ? 700 : 1500)
}
const wake = () => {
  document.body.classList.toggle('idle', document.hidden)
  poll()
}
document.addEventListener('visibilitychange', () => {
  wake()
  if (!document.hidden) loadConflicts()
})
window.addEventListener('focus', wake)

openTab(tab)
layout()
poll()
loadConflicts()
// tasklist и sc query — только пока окно на экране.
setInterval(() => { if (!document.hidden) loadConflicts() }, 30000)
