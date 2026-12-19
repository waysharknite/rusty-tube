//! Режим командной строки: `rusty-tube <ссылка> [параметры]` качает без TUI,
//! с сохранёнными настройками, которые можно переопределить параметрами.

use std::{
    ffi::OsString,
    fs,
    io::{IsTerminal, Write, stderr},
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use crate::{
    config::{self, AudioFormat, Browser, Config, Quality},
    download::{self, Kind},
    music,
    packages::Packages,
    timecode::{self, Section},
    worker::{CANCELLED, Event, Outcome, Progress, Worker},
};

const HELP: &str = "\
rusty-tube — загрузчик видео и музыки с YouTube

Использование:
  rusty-tube                         интерфейс в терминале
  rusty-tube <ссылка>... [параметры] скачать без интерфейса

Без параметров скачивается видео с настройками из интерфейса (F2). Из ссылки на видео
в плейлисте скачивается только это видео, ссылка на сам плейлист качается целиком.

Что качать:
  -p, --playlist          весь плейлист, даже если ссылка на одно видео из него
      --mp3               музыка в MP3 с обложкой и тегами (в папку для музыки)
  -a, --audio             музыка в формате из настроек
  -f, --format <формат>   формат музыки: opus, m4a, mp3 (включает --audio)
      --video-mp3         только звук из видео в MP3 (как «Конвертация в MP3»)

Видео:
  -q, --quality <высота>  best, 2160, 1440, 1080, 720, 480, 360
  -s, --subs              вжечь в видео субтитры (русские, иначе английские)

Участок:
      --from <время>      начало участка: 95, 2:03 или 1:02:03
      --to <время>        конец участка

Куда и как:
  -o, --output <папка>    папка загрузки вместо папки из настроек
      --proxy <порт>      SOCKS5-прокси на 127.0.0.1:<порт>
      --no-proxy          без прокси
      --cookies           взять вход в YouTube из браузера из настроек
      --browser <браузер> chrome, brave, firefox, safari, yandex (включает --cookies)
      --no-cookies        без cookie
      --refresh-cookies   заново забрать cookie из браузера перед загрузкой

  -h, --help              эта справка
  -V, --version           версия программы

Примеры:
  rusty-tube https://youtu.be/dQw4w9WgXcQ
  rusty-tube --mp3 \"https://www.youtube.com/watch?v=abc&list=PL123\"
  rusty-tube -p -q 720 \"https://www.youtube.com/watch?v=abc&list=PL123\"
  rusty-tube --from 1:00 --to 2:30 -o D:\\Clips https://youtu.be/abc";

/// Код выхода при прерывании Ctrl+C, как у шеллов.
const EXIT_INTERRUPTED: i32 = 130;

/// Ctrl+C нажат: дочерние процессы живут в своей консоли (группе) и сигнал
/// не получают, поэтому загрузку останавливаем сами.
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Default, PartialEq)]
struct Options {
    urls: Vec<String>,
    playlist: bool,
    mp3: bool,
    audio: bool,
    format: Option<AudioFormat>,
    video_mp3: bool,
    quality: Option<Quality>,
    subtitles: bool,
    from: Option<String>,
    to: Option<String>,
    output: Option<PathBuf>,
    /// `Some(None)` — `--no-proxy`.
    proxy: Option<Option<u16>>,
    /// `Some(false)` — `--no-cookies`.
    cookies: Option<bool>,
    browser: Option<Browser>,
    refresh_cookies: bool,
    help: bool,
    version: bool,
}

impl Options {
    fn kind(&self) -> Kind {
        if self.mp3 || self.audio || self.format.is_some() {
            Kind::Audio
        } else if self.video_mp3 {
            Kind::Mp3
        } else {
            Kind::Video
        }
    }

    fn section(&self) -> Result<Option<Section>, String> {
        if self.from.is_none() && self.to.is_none() {
            return Ok(None);
        }
        timecode::parse_section(
            self.from.as_deref().unwrap_or(""),
            self.to.as_deref().unwrap_or(""),
        )
        .map_err(|e| e.message)
    }

    /// Настройки из файла с поправками из параметров.
    fn apply(&self, config: &mut Config, kind: Kind) {
        if self.mp3 {
            config.audio_format = AudioFormat::Mp3;
        }
        if let Some(format) = self.format {
            config.audio_format = format;
        }
        if let Some(quality) = self.quality {
            config.quality = quality;
        }
        if let Some(dir) = &self.output {
            match kind {
                Kind::Video => config.download_dir = dir.clone(),
                Kind::Audio => config.music_dir = dir.clone(),
                Kind::Mp3 => config.mp3_dir = Some(dir.clone()),
            }
        }
        if let Some(proxy) = self.proxy {
            config.proxy_port = proxy;
        }
        if let Some(browser) = self.browser {
            config.browser = browser;
            config.no_cookies = false;
        }
        if let Some(cookies) = self.cookies {
            config.no_cookies = !cookies;
        }
    }
}

/// Запускать ли режим командной строки: есть хоть один аргумент.
pub fn requested(args: &[OsString]) -> bool {
    !args.is_empty()
}

/// Выполняет команду и возвращает код выхода.
pub fn run(args: Vec<OsString>) -> i32 {
    let options = match parse(args) {
        Ok(options) => options,
        Err(e) => {
            eprintln!("Ошибка: {e}\nСправка: rusty-tube --help");
            return 2;
        }
    };
    if options.help {
        println!("{HELP}");
        return 0;
    }
    if options.version {
        println!("rusty-tube {}", env!("CARGO_PKG_VERSION"));
        return 0;
    }
    match download_all(&options) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("Ошибка: {e}");
            if e == CANCELLED { EXIT_INTERRUPTED } else { 1 }
        }
    }
}

fn parse(args: Vec<OsString>) -> Result<Options, String> {
    let mut options = Options::default();
    let mut args = args.into_iter().map(|a| {
        a.into_string()
            .map_err(|a| format!("недопустимые символы в аргументе {}", a.to_string_lossy()))
    });
    let mut only_urls = false;
    while let Some(arg) = args.next() {
        let arg = arg?;
        if only_urls || !arg.starts_with('-') || arg == "-" {
            options.urls.push(arg);
            continue;
        }
        if arg == "--" {
            only_urls = true;
            continue;
        }
        // `--flag=значение` и `--flag значение`.
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) if name.starts_with("--") => {
                (name.to_string(), Some(value.to_string()))
            }
            _ => (arg.clone(), None),
        };
        let mut value = |what: &str| -> Result<String, String> {
            match inline.clone() {
                Some(v) => Ok(v),
                None => args
                    .next()
                    .transpose()?
                    .ok_or_else(|| format!("после {name} укажите {what}")),
            }
        };
        match name.as_str() {
            "-h" | "--help" | "/?" => options.help = true,
            "-V" | "--version" => options.version = true,
            "-p" | "--playlist" => options.playlist = true,
            "--mp3" => options.mp3 = true,
            "-a" | "--audio" | "--music" => options.audio = true,
            "-f" | "--format" => options.format = Some(parse_format(&value("формат")?)?),
            "--video-mp3" => options.video_mp3 = true,
            "-q" | "--quality" => options.quality = Some(parse_quality(&value("качество")?)?),
            "-s" | "--subs" | "--subtitles" => options.subtitles = true,
            "--from" => options.from = Some(value("время")?),
            "--to" => options.to = Some(value("время")?),
            "-o" | "--output" => options.output = Some(PathBuf::from(value("папку")?)),
            "--proxy" => options.proxy = Some(Some(parse_port(&value("порт")?)?)),
            "--no-proxy" => options.proxy = Some(None),
            "--cookies" => options.cookies = Some(true),
            "--no-cookies" => options.cookies = Some(false),
            "--browser" => options.browser = Some(parse_browser(&value("браузер")?)?),
            "--refresh-cookies" => options.refresh_cookies = true,
            _ => return Err(format!("неизвестный параметр {name}")),
        }
        if inline.is_some() && !takes_value(&name) {
            return Err(format!("у параметра {name} не бывает значения"));
        }
    }
    if options.help || options.version {
        return Ok(options);
    }
    if options.urls.is_empty() {
        return Err("не указана ссылка".into());
    }
    let audio = options.mp3 || options.audio || options.format.is_some();
    if audio && options.video_mp3 {
        return Err("--video-mp3 нельзя вместе с --mp3, --audio и --format".into());
    }
    if options.mp3 && options.format.is_some_and(|f| f != AudioFormat::Mp3) {
        return Err("--mp3 нельзя вместе с другим --format".into());
    }
    if options.subtitles && options.kind() != Kind::Video {
        return Err("субтитры встраиваются только в видео".into());
    }
    if options.quality.is_some() && options.kind() != Kind::Video {
        return Err("качество задаётся только для видео".into());
    }
    if options.cookies == Some(false) && (options.browser.is_some() || options.refresh_cookies) {
        return Err("--no-cookies нельзя вместе с --browser и --refresh-cookies".into());
    }
    options.section()?;
    Ok(options)
}

fn takes_value(name: &str) -> bool {
    matches!(
        name,
        "--format" | "--quality" | "--from" | "--to" | "--output" | "--proxy" | "--browser"
    )
}

fn parse_format(text: &str) -> Result<AudioFormat, String> {
    match text.to_lowercase().as_str() {
        "opus" => Ok(AudioFormat::Opus),
        "m4a" | "aac" => Ok(AudioFormat::M4a),
        "mp3" => Ok(AudioFormat::Mp3),
        _ => Err(format!(
            "неизвестный формат «{text}», доступны: opus, m4a, mp3"
        )),
    }
}

fn parse_quality(text: &str) -> Result<Quality, String> {
    let lower = text.to_lowercase();
    let height = lower.trim_end_matches('p');
    match height {
        "best" | "max" => Ok(Quality::Best),
        "4k" | "2160" => Ok(Quality::P2160),
        "2k" | "1440" => Ok(Quality::P1440),
        "1080" => Ok(Quality::P1080),
        "720" => Ok(Quality::P720),
        "480" => Ok(Quality::P480),
        "360" => Ok(Quality::P360),
        _ => Err(format!(
            "неизвестное качество «{text}», доступны: best, 2160, 1440, 1080, 720, 480, 360"
        )),
    }
}

fn parse_port(text: &str) -> Result<u16, String> {
    text.parse::<u16>()
        .ok()
        .filter(|port| *port > 0)
        .ok_or_else(|| format!("«{text}» — не номер порта"))
}

fn parse_browser(text: &str) -> Result<Browser, String> {
    let browser = match text.to_lowercase().as_str() {
        "chrome" => Browser::Chrome,
        "brave" => Browser::Brave,
        "firefox" => Browser::Firefox,
        "safari" => Browser::Safari,
        "yandex" => Browser::Yandex,
        _ => Browser::None,
    };
    if browser == Browser::None || !Browser::ALL.contains(&browser) {
        let names: Vec<String> = Browser::ALL
            .iter()
            .filter(|b| **b != Browser::None)
            .map(|b| format!("{b:?}").to_lowercase())
            .collect();
        return Err(format!(
            "неизвестный браузер «{text}», доступны: {}",
            names.join(", ")
        ));
    }
    Ok(browser)
}

/// Качает все ссылки по очереди. Код выхода 1, если хоть одна не скачалась.
fn download_all(options: &Options) -> Result<i32, String> {
    let kind = options.kind();
    let section = options.section()?;
    let mut config = Config::load().unwrap_or_default();
    options.apply(&mut config, kind);

    let packages = Packages::locate();
    if !packages.yt_dlp().is_file() {
        return Err(
            "yt-dlp не найден. Запустите rusty-tube без параметров: программа поставит \
             yt-dlp, ffmpeg и deno"
                .into(),
        );
    }
    install_interrupt_handler();

    let browser = config.cookie_browser();
    let refresh =
        options.refresh_cookies || options.browser.is_some() || !config::cookies_path().is_file();
    if browser != Browser::None && refresh {
        let yt_dlp = packages.yt_dlp();
        let path_env = packages.path_env();
        eprintln!("Получение cookie: {}", browser.label());
        let result = watch(Worker::spawn(move |ctx| {
            download::update_cookies(ctx, browser, &yt_dlp, &path_env).map(|count| {
                ctx.log(format!("Получено cookie из браузера: {count}"));
                Outcome::Done
            })
        }));
        match result {
            Err(e) if e == CANCELLED => return Err(e),
            Err(e) => eprintln!("Не удалось получить cookie: {e}"),
            Ok(_) => {}
        }
    }

    let mut failed = 0;
    for (i, input) in options.urls.iter().enumerate() {
        if options.urls.len() > 1 {
            eprintln!("\n[{} из {}] {input}", i + 1, options.urls.len());
        }
        let Some(url) = download::normalize_url(input) else {
            eprintln!("Ошибка: «{input}» — не ссылка");
            failed += 1;
            continue;
        };
        // Ссылку на сам плейлист (или альбом) иначе как целиком не скачать.
        let playlist = options.playlist
            || (download::is_playlist(&url) && !download::is_video_in_playlist(&url))
            || music::is_album(&url);
        let request = download::Request {
            url,
            kind,
            playlist,
            section,
            subtitles: options.subtitles,
            config: config.clone(),
            yt_dlp: packages.yt_dlp(),
            ffmpeg_dir: packages.ffmpeg_dir(),
            path_env: packages.path_env(),
        };
        let dir = download::target_dir(&request).to_path_buf();
        if let Err(e) = fs::create_dir_all(&dir) {
            eprintln!("Ошибка: не удалось создать папку {}: {e}", dir.display());
            failed += 1;
            continue;
        }
        eprintln!("Папка: {}", dir.display());
        match watch(Worker::spawn(move |ctx| download::run(ctx, request))) {
            Ok(Outcome::Download(summary)) => {
                for file in &summary.files {
                    println!("{file}");
                }
                if !summary.errors.is_empty() {
                    eprintln!("Не скачалось: {}", summary.errors.len());
                    failed += 1;
                }
            }
            Ok(_) => {}
            Err(e) if e == CANCELLED => return Err(e),
            Err(e) => {
                eprintln!("Ошибка: {e}");
                failed += 1;
            }
        }
    }
    Ok(if failed > 0 { 1 } else { 0 })
}

/// Печатает ход фоновой задачи и ждёт её результата. Ctrl+C отменяет задачу.
fn watch(worker: Worker) -> Result<Outcome, String> {
    let mut out = Printer::new();
    let mut cancelled = false;
    loop {
        if INTERRUPTED.load(Ordering::SeqCst) && !cancelled {
            cancelled = true;
            out.line("Прерывание…");
            worker.cancel();
        }
        let event = match worker.rx.recv_timeout(Duration::from_millis(100)) {
            Ok(event) => event,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                out.clear();
                return Err("фоновая задача завершилась без результата".into());
            }
        };
        match event {
            Event::Log(text) => out.line(&text),
            Event::Step(text) => out.step(text),
            Event::Progress(progress) => out.progress(&progress),
            Event::Item { index, total } => out.line(&format!("── {index} из {total}")),
            Event::Track(_) => {}
            Event::Finished(result) => {
                out.clear();
                return result;
            }
        }
    }
}

/// Вывод в stderr: шаги и сообщения строками, прогресс — одной обновляемой строкой.
struct Printer {
    tty: bool,
    last_step: String,
    /// На экране висит строка прогресса, её надо стереть перед следующим выводом.
    progress_shown: bool,
}

impl Printer {
    fn new() -> Self {
        Self {
            tty: stderr().is_terminal(),
            last_step: String::new(),
            progress_shown: false,
        }
    }

    fn width() -> usize {
        ratatui::crossterm::terminal::size()
            .map(|(w, _)| usize::from(w))
            .unwrap_or(80)
            .max(20)
    }

    fn clear(&mut self) {
        if self.progress_shown {
            eprint!("\r{}\r", " ".repeat(Self::width() - 1));
            let _ = stderr().flush();
            self.progress_shown = false;
        }
    }

    fn line(&mut self, text: &str) {
        self.clear();
        eprintln!("{text}");
    }

    fn step(&mut self, text: String) {
        if text != self.last_step {
            self.line(&format!("› {text}"));
            self.last_step = text;
        }
    }

    fn progress(&mut self, progress: &Progress) {
        if !self.tty || (progress.ratio.is_none() && progress.detail.is_empty()) {
            return;
        }
        let width = Self::width() - 1;
        let text = progress_line(progress, width);
        eprint!(
            "\r{text}{}",
            " ".repeat(width.saturating_sub(text.chars().count()))
        );
        let _ = stderr().flush();
        self.progress_shown = true;
    }
}

/// `[#########-----------]  45% 12.0 МБ из 30.0 МБ · …`, не шире `width` символов.
fn progress_line(progress: &Progress, width: usize) -> String {
    const BAR: usize = 20;
    let mut text = match progress.ratio {
        Some(ratio) => {
            let filled = (ratio * BAR as f64).round() as usize;
            format!(
                "[{}{}] {:>3.0}% ",
                "#".repeat(filled),
                "-".repeat(BAR - filled),
                ratio * 100.0
            )
        }
        None => String::new(),
    };
    text.push_str(&progress.detail);
    text.chars().take(width).collect()
}

#[cfg(windows)]
fn install_interrupt_handler() {
    use windows_sys::Win32::{Foundation::BOOL, System::Console::SetConsoleCtrlHandler};

    unsafe extern "system" fn handler(ctrl_type: u32) -> BOOL {
        // CTRL_C_EVENT и CTRL_BREAK_EVENT; закрытие окна и выход из системы — как обычно.
        if ctrl_type > 1 {
            return 0;
        }
        // Повторный Ctrl+C — выйти сразу.
        if INTERRUPTED.swap(true, Ordering::SeqCst) {
            return 0;
        }
        1
    }
    // SAFETY: обработчик только меняет атомарный флаг.
    unsafe {
        SetConsoleCtrlHandler(Some(handler), 1);
    }
}

#[cfg(unix)]
fn install_interrupt_handler() {
    extern "C" fn handler(_: libc::c_int) {
        if INTERRUPTED.swap(true, Ordering::SeqCst) {
            // SAFETY: _exit безопасен в обработчике сигнала.
            unsafe { libc::_exit(EXIT_INTERRUPTED) };
        }
    }
    // SAFETY: обработчик только меняет атомарный флаг или завершает процесс.
    unsafe {
        let handler = handler as extern "C" fn(libc::c_int) as *const () as libc::sighandler_t;
        libc::signal(libc::SIGINT, handler);
        libc::signal(libc::SIGTERM, handler);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_args(args: &[&str]) -> Result<Options, String> {
        parse(args.iter().map(OsString::from).collect())
    }

    #[test]
    fn plain_link_is_video() {
        let options = parse_args(&["https://youtu.be/abc"]).unwrap();
        assert_eq!(options.urls, ["https://youtu.be/abc"]);
        assert_eq!(options.kind(), Kind::Video);
        assert!(!options.playlist);
        assert_eq!(options.section(), Ok(None));
    }

    #[test]
    fn mp3_is_music_in_mp3() {
        let options = parse_args(&["--mp3", "https://youtu.be/abc"]).unwrap();
        assert_eq!(options.kind(), Kind::Audio);
        let mut config = Config::default();
        options.apply(&mut config, options.kind());
        assert_eq!(config.audio_format, AudioFormat::Mp3);
    }

    #[test]
    fn parses_values() {
        let options = parse_args(&[
            "-p",
            "-q",
            "720p",
            "--from=1:00",
            "--to",
            "2:30",
            "-o",
            "clips",
            "--proxy",
            "1080",
            "--browser=brave",
            "url",
        ])
        .unwrap();
        assert!(options.playlist);
        assert_eq!(options.quality, Some(Quality::P720));
        assert_eq!(
            options.section(),
            Ok(Some(Section {
                start: 60.0,
                end: Some(150.0)
            }))
        );
        let mut config = Config::default();
        options.apply(&mut config, Kind::Video);
        assert_eq!(config.download_dir, PathBuf::from("clips"));
        assert_eq!(config.proxy_port, Some(1080));
        assert_eq!(config.cookie_browser(), Browser::Brave);
    }

    #[test]
    fn output_goes_to_folder_of_kind() {
        let options = parse_args(&["-a", "-o", "music", "url"]).unwrap();
        let mut config = Config::default();
        options.apply(&mut config, options.kind());
        assert_eq!(config.music_dir, PathBuf::from("music"));
        assert_eq!(config.download_dir, config::default_download_dir());
    }

    #[test]
    fn overrides_saved_settings() {
        let options = parse_args(&["--no-proxy", "--no-cookies", "url"]).unwrap();
        let mut config = Config {
            proxy_port: Some(1080),
            no_cookies: false,
            ..Config::default()
        };
        options.apply(&mut config, Kind::Video);
        assert_eq!(config.proxy_port, None);
        assert_eq!(config.cookie_browser(), Browser::None);
    }

    #[test]
    fn rejects_bad_input() {
        assert!(parse_args(&[]).is_err());
        assert!(parse_args(&["--unknown", "url"]).is_err());
        assert!(parse_args(&["-q"]).is_err());
        assert!(parse_args(&["-q", "999", "url"]).is_err());
        assert!(parse_args(&["--mp3", "--subs", "url"]).is_err());
        assert!(parse_args(&["--mp3", "-f", "opus", "url"]).is_err());
        assert!(parse_args(&["--mp3", "--video-mp3", "url"]).is_err());
        assert!(parse_args(&["--from", "2:00", "--to", "1:00", "url"]).is_err());
        assert!(parse_args(&["--playlist=yes", "url"]).is_err());
        assert!(parse_args(&["--browser", "opera", "url"]).is_err());
        assert!(parse_args(&["--proxy", "0", "url"]).is_err());
    }

    #[test]
    fn help_needs_no_link() {
        assert!(parse_args(&["--help"]).unwrap().help);
        assert!(parse_args(&["-V"]).unwrap().version);
    }

    #[test]
    fn dash_dash_ends_options() {
        let options = parse_args(&["--", "-weird-id"]).unwrap();
        assert_eq!(options.urls, ["-weird-id"]);
    }

    #[test]
    fn progress_line_fits() {
        let progress = Progress {
            ratio: Some(0.5),
            detail: "12.0 МБ из 24.0 МБ".into(),
        };
        assert_eq!(
            progress_line(&progress, 200),
            "[##########----------]  50% 12.0 МБ из 24.0 МБ"
        );
        assert_eq!(progress_line(&progress, 10).chars().count(), 10);
    }
}
