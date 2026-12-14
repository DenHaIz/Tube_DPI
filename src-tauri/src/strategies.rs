//! Стратегии Flowseal (zapret-discord-youtube 2.0.0): файлы general*.bat разбираются в argv для winws2.
//! Подставляются те же переменные, что задаёт service.bat: пути, игровой фильтр и режим YouTube WS.
//! Так новые стратегии из релизов Flowseal работают без изменений в коде.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GameFilter {
    Disabled,
    All,
    Tcp,
    Udp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum YoutubeWs {
    Disabled,
    WsFake,
    WsDisorder,
    WsDisorder2,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Options {
    pub game_filter: GameFilter,
    pub game_tcp: String,
    pub game_udp: String,
    pub youtube_ws: YoutubeWs,
    /// Смена стратегии вручную во время игры с античитом без перезапуска winws2 (см. build_switchable).
    #[serde(default = "yes")]
    pub game_switch: bool,
}

fn yes() -> bool {
    true
}

impl Default for Options {
    fn default() -> Self {
        Self {
            game_filter: GameFilter::Disabled,
            game_tcp: "1024-65535".into(),
            game_udp: "1024-65535".into(),
            youtube_ws: YoutubeWs::WsDisorder,
            game_switch: true,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Strategy {
    /// Имя файла без .bat: «general (ALT2)».
    pub id: String,
    /// Короткое имя для интерфейса: «ALT2», «Основная».
    pub title: String,
}

pub struct Paths {
    pub root: PathBuf,
    pub bin: PathBuf,
    pub lists: PathBuf,
    pub lua: PathBuf,
}

impl Paths {
    pub fn new(root: &Path) -> Self {
        Self { root: root.to_path_buf(), bin: root.join("bin"), lists: root.join("lists"), lua: root.join("lua") }
    }
}

fn dir_var(p: &Path) -> String {
    let mut s = p.display().to_string();
    if !s.ends_with('\\') {
        s.push('\\');
    }
    s
}

pub fn list(paths: &Paths) -> Vec<Strategy> {
    let mut out: Vec<Strategy> = std::fs::read_dir(&paths.root)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            let lower = name.to_lowercase();
            (lower.starts_with("general") && lower.ends_with(".bat")).then(|| name[..name.len() - 4].to_string())
        })
        .map(|id| Strategy { title: title_of(&id), id })
        .collect();
    out.sort_by_key(|s| sort_key(&s.id));
    out
}

pub fn title_of(id: &str) -> String {
    match (id.find('('), id.rfind(')')) {
        (Some(a), Some(b)) if b > a => id[a + 1..b].to_string(),
        _ => "Основная".into(),
    }
}

/// Порядок как у Flowseal в проводнике: основная, ALT, ALT2…ALT14, затем остальные.
fn sort_key(id: &str) -> (u32, u32, String) {
    let t = title_of(id);
    if t == "Основная" {
        return (0, 0, t);
    }
    if let Some(rest) = t.strip_prefix("ALT") {
        let n = if rest.is_empty() { 1 } else { rest.parse().unwrap_or(99) };
        return (1, n, t);
    }
    (2, 0, t)
}

fn youtube_ws(opts: &Options, lua: &str) -> (String, String) {
    let (actions, extra) = match opts.youtube_ws {
        YoutubeWs::Disabled => return (String::new(), String::new()),
        YoutubeWs::WsFake => (
            "--lua-desync=fake:blob=gz:tcp_seq=-10000:tcp_ack=-66000:ip_id=zero:repeats=5 --lua-desync=multidisorder:pos=1,midsld:ip_id=zero",
            "--blob=gz:0x00000000",
        ),
        YoutubeWs::WsDisorder => ("--lua-desync=multidisorder:pos=1,midsld-1:ip_id=zero", ""),
        YoutubeWs::WsDisorder2 => ("--lua-desync=multidisorder:pos=1,sld+2,midsld+2,endhost-3:ip_id=zero", ""),
    };
    let mut options = format!(
        "--wf-tcp-empty=1 --ipcache-hostname=1 --lua-init=@\"{lua}wssize-compensate.lua\" --lua-init=@\"{lua}wssize-retry.lua\""
    );
    if !extra.is_empty() {
        options.push(' ');
        options.push_str(extra);
    }
    let profile = format!(
        "--name=GooglevideoWS --filter-tcp=443 --hostlist-domains=googlevideo.com --payload=all --in-range=-s1 \
         --lua-desync=wssize_first_retry --lua-desync=wssize_compensate --in-range=x --lua-desync=wssize:wsize=1:scale=1 \
         --payload=tls_client_hello {actions} --new"
    );
    (options, profile)
}

/// argv для winws2 из .bat-файла стратегии.
/// Порты игрового фильтра: только цифры, запятые и дефисы. Иное значение (из правленого
/// settings.json или окна) могло бы добавить winws2 свои аргументы — а он работает с правами администратора.
pub fn ports_ok(s: &str) -> bool {
    !s.is_empty() && s.len() <= 200 && s.chars().all(|c| c.is_ascii_digit() || c == ',' || c == '-')
}

/// Имя стратегии — только имя .bat в папке движка, без путей.
pub fn id_ok(id: &str) -> bool {
    !id.is_empty() && !id.contains(['\\', '/', ':', '"', '\0']) && !id.contains("..")
}

pub fn build_args(paths: &Paths, id: &str, opts: &Options) -> anyhow::Result<Vec<String>> {
    if !id_ok(id) {
        anyhow::bail!("недопустимое имя стратегии");
    }
    let mut opts = opts.clone();
    let def = Options::default();
    if !ports_ok(&opts.game_tcp) {
        opts.game_tcp = def.game_tcp.clone();
    }
    if !ports_ok(&opts.game_udp) {
        opts.game_udp = def.game_udp;
    }
    let opts = &opts;
    let text = std::fs::read_to_string(paths.root.join(format!("{id}.bat")))?;
    let command = extract_command(&text).ok_or_else(|| anyhow::anyhow!("в {id}.bat нет запуска winws2.exe"))?;

    let (gtcp, gudp, g) = match opts.game_filter {
        GameFilter::Disabled => ("12".to_string(), "12".to_string(), "12".to_string()),
        GameFilter::All => (opts.game_tcp.clone(), opts.game_udp.clone(), opts.game_tcp.clone()),
        GameFilter::Tcp => (opts.game_tcp.clone(), "12".into(), opts.game_tcp.clone()),
        GameFilter::Udp => ("12".into(), opts.game_udp.clone(), opts.game_udp.clone()),
    };
    let lua = dir_var(&paths.lua);
    let (ws_options, ws_profile) = youtube_ws(opts, &lua);
    let line = command
        .replace("%BIN%", &dir_var(&paths.bin))
        .replace("%LISTS%", &dir_var(&paths.lists))
        .replace("%LUA%", &lua)
        .replace("%GameFilterTCP%", &gtcp)
        .replace("%GameFilterUDP%", &gudp)
        .replace("%GameFilter%", &g)
        .replace("%YoutubeWSOptions%", &ws_options)
        .replace("%YoutubeWSProfile%", &ws_profile);
    if let Some(i) = line.find('%') {
        let rest = &line[i..];
        anyhow::bail!("неизвестная переменная в {id}.bat: {}", rest.chars().take(30).collect::<String>());
    }
    Ok(tokenize(&line))
}

// ---------- Сборка стратегий с переключателем ----------

/// Lua-переключатель (кладётся в папку lua движка) и файл с номером выбранной стратегии (в папке winws2).
pub const SELECT_LUA: &str = include_str!("../lua/tubedpi.lua");
pub const SELECT_FILE: &str = "tubedpi-strategy.txt";

/// Токены действий профиля: инструкции и фильтры --payload/--in-range/--out-range (действуют на следующие).
fn is_desync(t: &str) -> bool {
    ["--lua-desync=", "--payload=", "--in-range=", "--out-range="].iter().any(|p| t.starts_with(p))
}

/// Глобальные определения, которые объединяются из всех стратегий: блобы и Lua-скрипты.
fn is_merge(t: &str) -> bool {
    t.starts_with("--blob=") || t.starts_with("--lua-init=")
}

fn blob_name(t: &str) -> &str {
    t.trim_start_matches("--blob=").split(':').next().unwrap_or("")
}

fn split_profiles(args: &[String]) -> Vec<Vec<String>> {
    let mut out = vec![Vec::new()];
    for a in args {
        if a == "--new" {
            out.push(Vec::new());
        } else if let Some(last) = out.last_mut() {
            last.push(a.clone());
        }
    }
    out
}

fn plain_of(seg: &[String]) -> Vec<String> {
    seg.iter().filter(|t| !is_desync(t) && !is_merge(t)).cloned().collect()
}

fn desync_of(seg: &[String]) -> Vec<String> {
    seg.iter().filter(|t| is_desync(t)).cloned().collect()
}

/// Фильтры, с которыми переключатель вызывается для пакета: объединение фильтров всех инструкций профиля —
/// Lua вызывается для тех же пакетов, что и без переключателя (а не для каждого пакета видео).
fn selector_filters(blocks: &[&Vec<String>]) -> (String, String, String) {
    use std::collections::BTreeSet;
    let mut payloads = BTreeSet::new();
    let mut any_payload = false;
    let mut outs = BTreeSet::new();
    let mut ins = BTreeSet::new();
    for block in blocks {
        let (mut p, mut o, mut i) = ("all".to_string(), "a".to_string(), "x".to_string());
        for t in block.iter() {
            if let Some(v) = t.strip_prefix("--payload=") {
                p = v.to_string();
            } else if let Some(v) = t.strip_prefix("--out-range=") {
                o = v.to_string();
            } else if let Some(v) = t.strip_prefix("--in-range=") {
                i = v.to_string();
            } else {
                if p == "all" || p == "known" {
                    any_payload = true;
                } else {
                    payloads.extend(p.split(',').map(str::to_string));
                }
                outs.insert(o.clone());
                ins.insert(i.clone());
            }
        }
    }
    let payload = if any_payload || payloads.is_empty() { "all".to_string() } else { payloads.into_iter().collect::<Vec<_>>().join(",") };
    let one = |set: BTreeSet<String>, wide: &str, none: &str| match set.len() {
        0 => none.to_string(),
        1 => set.into_iter().next().unwrap_or_else(|| wide.to_string()),
        _ => wide.to_string(),
    };
    (payload, one(outs, "a", "a"), one(ins, "a", "x"))
}

/// Предел длины командной строки winws2: у Windows — 32 767 символов (одна стратегия — около 4 тысяч,
/// каждая следующая в сборке — около 2,4 тысячи; все 19 совместимых не помещаются — ошибка 206).
const CMDLINE_BUDGET: usize = 30_000;

fn cmdline_len(args: &[String]) -> usize {
    // Пробел и кавычки вокруг каждого аргумента + путь к exe.
    args.iter().map(|a| a.len() + 3).sum::<usize>() + 300
}

/// Аргументы winws2 со стратегиями, совместимыми с выбранной (те же профили и фильтры, разные только
/// инструкции): инструкции каждой помечены strategy=N, перед ними — переключатель tubedpi_select. Выбранная —
/// номер 1, без файла выбора работает она одна. Сначала — `prefer` (рабочие в этой сети), потом остальные,
/// пока командная строка помещается. Возвращает аргументы и имена стратегий по номерам (индекс + 1).
pub fn build_switchable(paths: &Paths, selected: &str, opts: &Options, prefer: &[String]) -> anyhow::Result<(Vec<String>, Vec<String>)> {
    let base = build_args(paths, selected, opts)?;
    let base_segs = split_profiles(&base);
    let base_plain: Vec<Vec<String>> = base_segs.iter().map(|s| plain_of(s)).collect();
    let mut ids = vec![selected.to_string()];
    let mut descs: Vec<Vec<Vec<String>>> = vec![base_segs.iter().map(|s| desync_of(s)).collect()];
    let mut merges: Vec<String> = base.iter().filter(|t| is_merge(t)).cloned().collect();
    let mut extra: Vec<String> = Vec::new();
    let all = list(paths);
    let mut order: Vec<String> = prefer.iter().filter(|p| all.iter().any(|s| &s.id == *p)).cloned().collect();
    order.extend(all.iter().map(|s| s.id.clone()));
    let mut seen = std::collections::HashSet::new();
    order.retain(|id| id != selected && seen.insert(id.clone()));
    let mut best: Option<(Vec<String>, Vec<String>)> = None;
    for id in order {
        let Ok(args) = build_args(paths, &id, opts) else { continue };
        let segs = split_profiles(&args);
        if segs.len() != base_segs.len() || segs.iter().zip(&base_plain).any(|(seg, plain)| &plain_of(seg) != plain) {
            continue;
        }
        let new: Vec<String> = args.iter().filter(|t| is_merge(t) && !merges.contains(t)).cloned().collect();
        // Блоб с тем же именем, но другим содержимым — две стратегии не уживутся в одном запуске.
        if new.iter().any(|t| t.starts_with("--blob=") && merges.iter().any(|m| m.starts_with("--blob=") && blob_name(m) == blob_name(t))) {
            continue;
        }
        let mut try_ids = ids.clone();
        try_ids.push(id.clone());
        let mut try_descs = descs.clone();
        try_descs.push(segs.iter().map(|s| desync_of(s)).collect());
        let mut try_extra = extra.clone();
        try_extra.extend(new.iter().cloned());
        let out = assemble(paths, &base_segs, &try_descs, &try_extra)?;
        if cmdline_len(&out) > CMDLINE_BUDGET {
            continue;
        }
        merges.extend(new);
        extra = try_extra;
        ids = try_ids;
        descs = try_descs;
        best = Some((out, ids.clone()));
    }
    best.ok_or_else(|| anyhow::anyhow!("нет совместимых стратегий"))
}

fn assemble(paths: &Paths, base_segs: &[Vec<String>], descs: &[Vec<Vec<String>>], extra: &[String]) -> anyhow::Result<Vec<String>> {
    let lua_init = format!("--lua-init=@{}tubedpi.lua", dir_var(&paths.lua));
    let mut out = Vec::new();
    for (k, seg) in base_segs.iter().enumerate() {
        if k > 0 {
            out.push("--new".to_string());
        }
        let blocks: Vec<&Vec<String>> = descs.iter().map(|d| &d[k]).collect();
        if blocks.iter().all(|b| *b == blocks[0]) {
            out.extend(seg.iter().cloned());
        } else {
            out.extend(seg.iter().filter(|t| !is_desync(t)).cloned());
            let (p, o, i) = selector_filters(&blocks);
            out.push(format!("--payload={p}"));
            out.push(format!("--out-range={o}"));
            out.push(format!("--in-range={i}"));
            out.push("--lua-desync=tubedpi_select".to_string());
            for (j, block) in blocks.iter().enumerate() {
                out.extend(["--payload=all".to_string(), "--out-range=a".to_string(), "--in-range=x".to_string()]);
                for t in block.iter() {
                    if t.starts_with("--lua-desync=") {
                        out.push(format!("{t}:strategy={}", j + 1));
                    } else {
                        out.push(t.clone());
                    }
                }
            }
        }
        // Блобы и скрипты остальных стратегий и сам переключатель — после последнего --lua-init выбранной.
        if k == 0 {
            let at = out.iter().rposition(|t| t.starts_with("--lua-init=")).ok_or_else(|| anyhow::anyhow!("в стратегии нет --lua-init"))?;
            let mut add = extra.to_vec();
            add.push(lua_init.clone());
            out.splice(at + 1..at + 1, add);
        }
    }
    Ok(out)
}

/// Положить переключатель в папку lua движка (если его там нет или он другой).
pub fn ensure_select_lua(paths: &Paths) -> anyhow::Result<()> {
    let p = paths.lua.join("tubedpi.lua");
    if std::fs::read_to_string(&p).ok().as_deref() != Some(SELECT_LUA) {
        std::fs::write(&p, SELECT_LUA)?;
    }
    Ok(())
}

/// Номер стратегии для переключателя (работающий winws2 читает его не позже чем через секунду).
pub fn write_selection(paths: &Paths, n: usize) -> anyhow::Result<()> {
    let p = paths.bin.join(SELECT_FILE);
    let tmp = paths.bin.join(format!("{SELECT_FILE}.tmp"));
    std::fs::write(&tmp, format!("{n}\n"))?;
    std::fs::rename(&tmp, &p)?;
    Ok(())
}

/// Текст после `winws2.exe"` до конца команды: строки, оканчивающиеся на ^, склеиваются, пустые пропускаются.
fn extract_command(text: &str) -> Option<String> {
    let mut lines = text.lines();
    let first = loop {
        let line = lines.next()?;
        // to_ascii_lowercase не меняет длину строки в байтах: индекс годится для исходной строки.
        let lower = line.to_ascii_lowercase();
        if let Some(i) = lower.find("winws2.exe\"") {
            break line[i + "winws2.exe\"".len()..].to_string();
        }
    };
    let mut parts = Vec::new();
    let mut cont = first.trim_end().ends_with('^');
    parts.push(first.trim_end().trim_end_matches('^').to_string());
    for line in lines {
        if !cont {
            break;
        }
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        cont = t.ends_with('^');
        parts.push(t.trim_end_matches('^').to_string());
    }
    Some(parts.join(" "))
}

/// Разбор как у cmd: пробелы вне кавычек разделяют аргументы, сами кавычки убираются.
fn tokenize(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut has = false;
    for c in line.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                has = true;
            }
            c if c.is_whitespace() && !quoted => {
                if has {
                    out.push(std::mem::take(&mut cur));
                    has = false;
                }
            }
            c => {
                cur.push(c);
                has = true;
            }
        }
    }
    if has {
        out.push(cur);
    }
    out
}

/// Пользовательские списки, которые ждут стратегии (как load_user_lists в service.bat).
pub fn ensure_user_lists(paths: &Paths) {
    let files = [
        ("ipset-exclude-user.txt", "203.0.113.113/32\n"),
        ("list-general-user.txt", "# Never leave this file empty\ndomain.example.abc\n"),
        ("list-exclude-user.txt", "domain.example.abc\n"),
    ];
    for (name, content) in files {
        let p = paths.lists.join(name);
        // Нет файла или он пустой (winws2 с пустым списком не запускается) — исходное содержимое.
        let empty = std::fs::read_to_string(&p).map(|t| t.trim().is_empty()).unwrap_or(true);
        if empty {
            let _ = std::fs::write(p, content);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IpsetMode {
    /// Заглушка 203.0.113.113/32 — профили по IP ничего не ловят (по умолчанию у Flowseal).
    None,
    /// Пустой файл — профили по IP ловят всё.
    Any,
    /// Полный список из ipset-all.txt.backup.
    Loaded,
}

pub fn ipset_mode(paths: &Paths) -> IpsetMode {
    let text = std::fs::read_to_string(paths.lists.join("ipset-all.txt")).unwrap_or_default();
    if text.trim().is_empty() {
        IpsetMode::Any
    } else if text.contains("203.0.113.113/32") {
        IpsetMode::None
    } else {
        IpsetMode::Loaded
    }
}

pub fn set_ipset_mode(paths: &Paths, mode: IpsetMode) -> anyhow::Result<()> {
    let target = paths.lists.join("ipset-all.txt");
    let backup = paths.lists.join("ipset-all.txt.backup");
    // Полный список, если он сейчас загружен, сохраняется как резервная копия.
    if ipset_mode(paths) == IpsetMode::Loaded {
        std::fs::copy(&target, &backup)?;
    }
    match mode {
        IpsetMode::None => std::fs::write(&target, "203.0.113.113/32\n")?,
        IpsetMode::Any => std::fs::write(&target, "")?,
        IpsetMode::Loaded => {
            if !backup.exists() {
                anyhow::bail!("нет полного списка ipset-all.txt.backup");
            }
            std::fs::copy(&backup, &target)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_injected_ports_and_paths() {
        assert!(ports_ok("1024-65535"));
        assert!(ports_ok("80,443,1000-2000"));
        assert!(!ports_ok("1 --debug=@C:\\x"));
        assert!(!ports_ok(""));
        assert!(id_ok("general (ALT4)"));
        assert!(!id_ok("..\\..\\x"));
        assert!(!id_ok("C:\\x"));
    }

    #[test]
    fn tokenize_strips_quotes() {
        let t = tokenize(r#"--lua-init=@"C:\a b\x.lua" --name="Domain Quic"  --new"#);
        assert_eq!(t, vec![r"--lua-init=@C:\a b\x.lua", "--name=Domain Quic", "--new"]);
    }

    #[test]
    fn extract_joins_caret_lines() {
        let bat = "set X=1\nstart \"z\" /min \"%BIN%winws2.exe\" --a=1 ^\n\n--b=2 ^\n--c=3\n\necho done\n";
        assert_eq!(extract_command(bat).unwrap().split_whitespace().collect::<Vec<_>>(), vec!["--a=1", "--b=2", "--c=3"]);
    }

    #[test]
    fn titles_and_order() {
        assert_eq!(title_of("general"), "Основная");
        assert_eq!(title_of("general (ALT10)"), "ALT10");
        let mut v = vec!["general (ALT10)", "general (ALT2)", "general", "general (ALT)", "general (EXP)"];
        v.sort_by_key(|s| sort_key(s));
        assert_eq!(v, vec!["general", "general (ALT)", "general (ALT2)", "general (ALT10)", "general (EXP)"]);
    }

    /// Все стратегии настоящего релиза Flowseal разбираются без неизвестных переменных.
    #[test]
    fn real_release_parses() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../engine");
        if !root.join("bin/winws2.exe").exists() {
            return;
        }
        let paths = Paths::new(&root);
        let all = list(&paths);
        assert!(all.len() >= 20, "стратегий: {}", all.len());
        for ws in [YoutubeWs::Disabled, YoutubeWs::WsFake, YoutubeWs::WsDisorder, YoutubeWs::WsDisorder2] {
            for gf in [GameFilter::Disabled, GameFilter::All] {
                let opts = Options { youtube_ws: ws, game_filter: gf, ..Options::default() };
                for s in &all {
                    let args = build_args(&paths, &s.id, &opts).unwrap();
                    assert!(args.iter().any(|a| a.starts_with("--wf-tcp-out=")), "{}", s.id);
                    assert!(args.iter().all(|a| !a.contains('"') && !a.contains('^')), "{}", s.id);
                }
            }
        }
    }

    /// Сборка с переключателем из настоящего релиза: выбранная — номер 1, в профилях с разными инструкциями
    /// переключатель стоит первым и у каждой инструкции есть strategy=N, число профилей — как у выбранной.
    #[test]
    fn real_release_switchable() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../engine");
        if !root.join("bin/winws2.exe").exists() {
            return;
        }
        let paths = Paths::new(&root);
        for s in list(&paths) {
            let opts = Options::default();
            let Ok((args, ids)) = build_switchable(&paths, &s.id, &opts, &[]) else {
                println!("{}: без сборки", s.id);
                continue;
            };
            assert_eq!(ids[0], s.id);
            assert!(ids.len() >= 2);
            let single = build_args(&paths, &s.id, &opts).unwrap();
            let news = |a: &[String]| a.iter().filter(|t| *t == "--new").count();
            assert_eq!(news(&args), news(&single), "{}", s.id);
            assert_eq!(args.iter().filter(|a| a.ends_with("tubedpi.lua")).count(), 1);
            for seg in split_profiles(&args) {
                let desync: Vec<&String> = seg.iter().filter(|t| t.starts_with("--lua-desync=")).collect();
                if desync.first().is_some_and(|d| *d == "--lua-desync=tubedpi_select") {
                    assert!(desync[1..].iter().all(|d| d.contains(":strategy=")), "{}", s.id);
                    let n: Vec<usize> = desync[1..].iter().filter_map(|d| d.rsplit(":strategy=").next()?.parse().ok()).collect();
                    assert_eq!(n.iter().max().copied(), Some(ids.len()), "{}", s.id);
                }
            }
            let len = |a: &[String]| a.iter().map(|t| t.len() + 3).sum::<usize>();
            assert!(cmdline_len(&args) <= CMDLINE_BUDGET, "{}", s.id);
            println!("{}: в сборке {}, длина {} (одна — {})", s.id, ids.len(), len(&args), len(&single));
        }
    }
}
