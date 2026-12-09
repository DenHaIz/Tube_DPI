// Меню трея: состояние из Rust (tray_view) раз в секунду, пока меню открыто; действия — те же команды, что у окна.
const invoke = window.__TAURI__.core.invoke
const $ = (id) => document.getElementById(id)
let v = null
let listKey = ''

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
  // Высота окна — по содержимому: Rust ставит размер и место у значка в трее.
  invoke('tray_fit', { height: Math.ceil($('card').getBoundingClientRect().height) }).catch(() => {})
}

function render() {
  if (!v) return
  document.documentElement.dataset.theme = v.look
  const st = $('status')
  st.className = 'main-status ' + ({ ok: 'on', warn: 'bad', bad: 'bad', busy: 'busy', off: '' }[v.kind] || '')
  $('status-text').textContent = v.status

  const by = $('bypass')
  by.classList.toggle('on', v.enabled)
  by.setAttribute('aria-checked', String(v.enabled))
  by.disabled = !v.elevated
  $('bypass-sub').textContent = v.enabled ? v.strategy : 'Выключено'

  const tg = $('tg')
  tg.classList.toggle('on', v.tg)
  tg.setAttribute('aria-checked', String(v.tg))
  $('tg-sub').textContent = v.tg ? (v.tg_running ? 'Прокси работает' : 'Прокси запускается…') : 'Прокси выключен'
  $('tg-connect').hidden = !v.tg_running

  const check = $('check')
  check.textContent = v.checking ? 'Проверяю…' : 'Проверить'
  check.disabled = !v.can_check || v.checking
  const pick = $('pick')
  pick.textContent = v.picking ? 'Стоп' : 'Подобрать'
  pick.disabled = !v.elevated

  $('strategy-name').textContent = v.strategy
  const key = JSON.stringify([v.strategies, v.selected, v.picking])
  if (key !== listKey) {
    listKey = key
    const items = [button('Подобрать автоматически', 'auto', false, () => call(v.picking ? 'cancel_pick' : 'auto_pick'))]
    for (const s of v.strategies) items.push(button(s.title, '', s.id === v.selected, () => call('select_strategy', { id: s.id })))
    $('strategy-list').replaceChildren(...items)
  }

  const up = $('update')
  up.hidden = !v.update_enabled
  up.textContent = v.update
}

function button(text, cls, active, run) {
  const b = document.createElement('button')
  b.textContent = text
  if (cls) b.className = cls
  if (active) b.classList.add('active')
  b.onclick = run
  return b
}

async function refresh() {
  try {
    v = await invoke('tray_view')
    render()
  } catch (e) {
    console.error(e)
  }
}

$('bypass').onclick = () => call('set_enabled', { on: !v.enabled })
$('tg').onclick = () => call('set_flag', { name: 'telegram', value: !v.tg })
$('tg-connect').onclick = () => call('tg_open')
$('check').onclick = () => call('run_checks')
$('pick').onclick = () => call(v.picking ? 'cancel_pick' : 'auto_pick')
$('strategy-toggle').onclick = () => {
  const open = !$('strategy-wrap').classList.contains('open')
  $('strategy-wrap').classList.toggle('open', open)
  $('strategy-toggle').classList.toggle('open', open)
}
$('open').onclick = () => invoke('tray_open_main')
$('update').onclick = () => call('install_update')
$('quit').onclick = () => invoke('tray_quit')
document.addEventListener('keydown', (e) => e.key === 'Escape' && invoke('tray_hide'))

new ResizeObserver(fit).observe($('card'))
// Меню открыто снова (окно не пересоздавалось) — сразу свежее состояние.
window.trayShown = () => {
  $('strategy-wrap').classList.remove('open')
  $('strategy-toggle').classList.remove('open')
  refresh()
}
refresh().then(fit)
setInterval(() => !document.hidden && refresh(), 1000)
