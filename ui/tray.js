// Меню трея: состояние из Rust (tray_view) раз в секунду, пока меню открыто; действия — те же команды, что у окна.
const invoke = window.__TAURI__.core.invoke
const $ = (id) => document.getElementById(id)
let v = null

async function call(cmd, args) {
  try {
    return await invoke(cmd, args)
  } catch (e) {
    console.error(e)
  } finally {
    await refresh()
  }
}

function fit() {
  // Высота окна — по содержимому: Rust ставит размер и место у курсора.
  invoke('tray_fit', { height: Math.ceil($('card').getBoundingClientRect().height) }).catch(() => {})
}

function check(el, on) {
  el.classList.toggle('checked', on)
  el.setAttribute('aria-checked', String(on))
}

function render() {
  if (!v) return
  document.documentElement.dataset.theme = v.look
  $('status').className = 'menu-status ' + ({ ok: 'on', warn: 'warn', bad: 'bad', busy: 'busy', off: '' }[v.kind] || '')
  $('status-text').textContent = v.status
  $('status').title = v.status

  // Как в окне: подбор сам включит обход, нажатие во время него — остановить и выключить.
  check($('bypass'), v.enabled || v.picking)
  $('bypass').disabled = !v.elevated
  // Подсказка справа сжимается с многоточием (tray.css) — полное имя стратегии во всплывающей подсказке.
  $('bypass-hint').textContent = v.enabled && !v.picking ? v.strategy : ''
  $('bypass-hint').title = $('bypass-hint').textContent

  check($('tg'), v.tg)
  $('tg-hint').textContent = v.tg && !v.tg_running ? 'запуск…' : ''

  $('update').hidden = !v.update_enabled
  $('update-text').textContent = v.update
}

async function refresh() {
  try {
    v = await invoke('tray_view')
    render()
  } catch (e) {
    console.error(e)
  }
}

$('bypass').onclick = () => call('set_enabled', { on: !(v.enabled || v.picking) })
$('tg').onclick = () => call('set_flag', { name: 'telegram', value: !v.tg })
$('open').onclick = () => invoke('tray_open_main')
$('update').onclick = () => {
  invoke('tray_hide')
  call('install_update')
}
$('quit').onclick = () => invoke('tray_quit')
document.addEventListener('keydown', (e) => {
  if (e.key === 'Escape') invoke('tray_hide')
  // Стрелки — по пунктам, как в меню Windows.
  if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
    const items = [...document.querySelectorAll('.item')].filter((b) => !b.hidden && !b.disabled)
    const i = items.indexOf(document.activeElement)
    const next = e.key === 'ArrowDown' ? (i + 1) % items.length : (i - 1 + items.length) % items.length
    items[next]?.focus()
    e.preventDefault()
  }
})
document.addEventListener('contextmenu', (e) => e.preventDefault())

new ResizeObserver(fit).observe($('card'))
// Меню открыто снова (окно не пересоздавалось) — сразу свежее состояние.
window.trayShown = () => {
  document.activeElement?.blur()
  refresh()
}
refresh().then(fit)
setInterval(() => !document.hidden && refresh(), 1000)
