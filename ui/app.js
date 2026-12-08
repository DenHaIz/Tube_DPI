// Интерфейс Tube DPI: состояние берётся из Rust раз в секунду (get_state), действия — через invoke.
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

function toast(text) {
  const el = document.createElement('div')
  el.className = 'toast'
  el.textContent = text
  $('toasts').appendChild(el)
  setTimeout(() => el.remove(), 2600)
}

async function call(cmd, args) {
  try {
    return await invoke(cmd, args)
  } catch (e) {
    toast(String(e))
    throw e
  } finally {
    refresh()
  }
}

// ---------- Листы ----------

function openSheet(id) {
  const el = $(id)
  el.classList.remove('hidden', 'closing')
  el.querySelector('button')?.focus()
  refresh()
}

function closeSheet(el) {
  if (el.classList.contains('hidden')) return
  el.classList.add('closing')
  setTimeout(() => el.classList.add('hidden'), 120)
}

for (const sheet of document.querySelectorAll('.backdrop')) {
  sheet.addEventListener('click', (e) => {
    if (e.target === sheet || e.target.closest('[data-close]')) closeSheet(sheet)
  })
}
document.addEventListener('keydown', (e) => {
  if (e.key === 'Escape') document.querySelectorAll('.backdrop:not(.hidden)').forEach(closeSheet)
})

for (const b of document.querySelectorAll('.disclosure')) {
  b.onclick = () => {
    const open = b.getAttribute('aria-expanded') !== 'true'
    b.setAttribute('aria-expanded', String(open))
    $(b.dataset.toggle).classList.toggle('open', open)
    if (b.dataset.toggle === 'journal' && open) refresh()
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
  if (!state) return
  const items = []
  if (!state.engine_ok) items.push(banner('Не найден движок — переустановите Tube DPI', 'danger'))
  if (conflicts.length) {
    items.push(
      banner('Работает другая программа обхода', 'warning', {
        label: 'Остановить её',
        run: async () => {
          conflicts = await call('stop_conflicts')
          renderBanners()
        }
      })
    )
  }
  if (state.notice) {
    const bad = /не |Нет |Нужны|Ни одна/.test(state.notice)
    items.push(banner(state.notice, bad ? 'warning' : '', { label: 'OK', run: () => call('dismiss_notice') }))
  }
  $('banners').replaceChildren(...items)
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

function render() {
  const s = state
  const on = s.settings.enabled
  const picking = s.picking

  $('update').classList.toggle('hidden', !s.update)
  if (s.update) $('update').textContent = `Обновление ${s.update.version}`
  $('version').textContent = s.version

  // Обход.
  setSwitch($('toggle'), on)
  $('toggle').disabled = !s.engine_ok
  if (picking) {
    setStatus($('status'), $('status-text'), 'busy', picking.total ? `Подбираю стратегию: ${picking.index} из ${picking.total}` : 'Проверяю сеть…')
  } else if (on && s.running) {
    setStatus($('status'), $('status-text'), 'on', 'Включено')
  } else if (on) {
    setStatus($('status'), $('status-text'), 'bad', 'Не запущено')
  } else {
    setStatus($('status'), $('status-text'), '', 'Выключено')
  }
  $('progress').classList.toggle('hidden', !picking)
  if (picking && picking.total) $('progress-bar').style.width = `${(picking.index / picking.total) * 100}%`
  $('strategy-name').textContent = strategyTitle(s.settings.strategy)
  $('pick').textContent = picking ? 'Остановить подбор' : 'Подобрать'
  $('pick2').textContent = picking ? 'Остановить подбор' : 'Подобрать автоматически'
  $('pick').disabled = $('pick2').disabled = !s.engine_ok

  // Проверки — только когда обход работает или идёт подбор.
  const byId = Object.fromEntries(s.checks.map((c) => [c.id, c]))
  const showChecks = (on || picking) && s.checks.length
  $('checks').replaceChildren(
    ...(showChecks
      ? CHECKS.map((c) => {
          const r = byId[c.id]
          const el = document.createElement('span')
          el.className = `chip ${r ? (r.ok ? 'ok' : 'fail') : ''}`
          el.title = r ? (r.ok ? `${r.ms} мс` : r.error || 'ошибка') : ''
          el.innerHTML = '<span class="dot"></span>'
          el.append(c.title)
          return el
        })
      : [])
  )
  $('check').disabled = s.checking || !!picking
  $('check').textContent = s.checking ? 'Проверяю…' : 'Проверить'

  // Список стратегий.
  const list = $('strategy-list')
  const key = s.strategies.map((x) => x.id).join('|') + '#' + s.settings.strategy + '#' + s.settings.good.join('|') + '#' + !!picking
  if (list.dataset.key !== key) {
    list.dataset.key = key
    list.replaceChildren(
      ...s.strategies.map((x) => {
        const b = document.createElement('button')
        b.className = x.id === s.settings.strategy ? 'active' : ''
        b.disabled = !!picking
        b.innerHTML = '<span class="radio"></span><span class="name"></span>'
        b.querySelector('.name').textContent = x.title
        if (s.settings.good.includes(x.id)) {
          const t = document.createElement('span')
          t.className = 'tag'
          t.textContent = 'работала'
          b.appendChild(t)
        }
        b.onclick = () => call('select_strategy', { id: x.id })
        return b
      })
    )
  }

  // Telegram.
  const tgOn = s.settings.tg_enabled
  setSwitch($('tg'), tgOn)
  if (tgOn && s.tg_running) setStatus($('tg-status'), $('tg-text'), 'on', 'Прокси работает')
  else if (tgOn) setStatus($('tg-status'), $('tg-text'), 'busy', 'Запускаю…')
  else setStatus($('tg-status'), $('tg-text'), '', 'Выключено')
  $('tg-actions').classList.toggle('hidden', !tgOn)

  // Настройки.
  if (document.activeElement !== $('ws')) $('ws').value = s.settings.options.youtube_ws
  setSegmented($('game'), s.settings.options.game_filter)
  setSegmented($('ipset'), s.ipset)
  for (const el of document.querySelectorAll('[data-flag]')) {
    const f = el.dataset.flag
    setSwitch(el, f === 'autostart' ? s.autostart : s.settings[f])
  }
  renderBanners()
}

async function refresh() {
  try {
    state = await invoke('get_state')
    render()
  } catch (e) {
    console.error(e)
  }
  if ($('journal').classList.contains('open') && !$('settings-sheet').classList.contains('hidden')) {
    const box = $('log')
    const atBottom = box.scrollTop + box.clientHeight >= box.scrollHeight - 8
    box.textContent = (await invoke('get_log')).join('\n') || 'Пока пусто'
    if (atBottom) box.scrollTop = box.scrollHeight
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
$('tg-copy').onclick = async () => {
  try {
    await navigator.clipboard.writeText(state.tg_link)
    toast('Ссылка скопирована')
  } catch {
    toast('Не удалось скопировать')
  }
}

const options = () => ({ ...state.settings.options })
$('ws').onchange = (e) => call('set_options', { options: { ...options(), youtube_ws: e.target.value } })
for (const b of $('game').querySelectorAll('button')) {
  b.onclick = () => call('set_options', { options: { ...options(), game_filter: b.dataset.v } })
}
for (const b of $('ipset').querySelectorAll('button')) {
  b.onclick = () => call('set_ipset', { mode: b.dataset.v })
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
$('update').onclick = () => state.update && call('open_url', { url: state.update.url })

// Окно скрыто в трей — опрос реже.
let timer = null
function schedule() {
  clearInterval(timer)
  timer = setInterval(refresh, document.hidden ? 5000 : 1000)
}
document.addEventListener('visibilitychange', () => {
  schedule()
  if (!document.hidden) loadConflicts()
})

refresh()
schedule()
loadConflicts()
setInterval(loadConflicts, 30000)
