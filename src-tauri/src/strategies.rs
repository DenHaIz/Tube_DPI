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

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Options {
    pub game_filter: GameFilter,
    pub game_tcp: String,
    pub game_udp: String,
    pub youtube_ws: YoutubeWs,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            game_filter: GameFilter::Disabled,
            game_tcp: "1024-65535".into(),
            game_udp: "1024-65535".into(),
            youtube_ws: YoutubeWs::WsDisorder,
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
        if !p.exists() {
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
}
