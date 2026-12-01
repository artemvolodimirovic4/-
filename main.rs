use enigo::{Axis, Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};
use teloxide::net::Download;
use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
    time::Duration,
};
use teloxide::{
    prelude::*,
    types::{ChatId, MessageId, InlineKeyboardButton as Btn, InlineKeyboardMarkup as Kb, InputFile, InputMedia, InputMediaPhoto},
    utils::command::BotCommands,
};

#[derive(Clone)]
struct Owner(u64);

// Реєстр шляхів: у callback_data ліміт 64 байти, тому передаємо лише індекс.
// Однакові шляхи не дублюються (HashMap для зворотного пошуку) — це економить
// пам'ять і робить id для тієї самої папки стабільним між оновленнями екрана.
#[derive(Default)]
struct PathsReg {
    list: Vec<PathBuf>,
    index: std::collections::HashMap<PathBuf, usize>,
}
type Paths = Arc<Mutex<PathsReg>>;
// Буфер обміну файлового менеджера: (шлях, чи це "вирізати" тобто перемістити)
type Clip = Arc<Mutex<Option<(PathBuf, bool)>>>;

fn reg(paths: &Paths, p: PathBuf) -> usize {
    let mut r = paths.lock().unwrap();
    if let Some(&id) = r.index.get(&p) {
        return id;
    }
    // дуже рідкісний запобіжник від нескінченного росту при багатогодинній роботі
    if r.list.len() > 50_000 {
        r.list.clear();
        r.index.clear();
    }
    let id = r.list.len();
    r.index.insert(p.clone(), id);
    r.list.push(p);
    id
}

fn get(paths: &Paths, id: usize) -> Option<PathBuf> {
    paths.lock().unwrap().list.get(id).cloned()
}

// ---------- Керування клавіатурою та мишею ----------
#[derive(Clone, Copy, PartialEq)]
enum Pending {
    Type,
    Sh,
}

struct CtlState {
    delay_ms: u64,            // пауза перед скріншотом після дії
    n: u64,                   // лічильник дій (щоб підпис кадру щоразу змінювався)
    pending: Option<Pending>, // чекаємо наступне текстове повідомлення
    hold_ms: u64, // скільки утримувати клавішу/кнопку (0 = короткий тап)
    step: i32,    // крок руху миші в пікселях
}
type Ctl = Arc<Mutex<CtlState>>;

fn parse_key(s: &str) -> Option<Key> {
    let l = s.trim().to_lowercase();
    #[cfg(windows)]
    {
        let mut ch = l.chars();
        if let (Some(c), None) = (ch.next(), ch.next()) {
            if c.is_ascii_alphanumeric() {
                return Some(Key::Other(c.to_ascii_uppercase() as u32));
            }
        }
    }
    Some(match l.as_str() {
        "space" => Key::Space,
        "enter" | "return" => Key::Return,
        "esc" | "escape" => Key::Escape,
        "tab" => Key::Tab,
        "shift" => Key::Shift,
        "ctrl" | "control" => Key::Control,
        "alt" => Key::Alt,
        "win" | "meta" => Key::Meta,
        "backspace" => Key::Backspace,
        "delete" | "del" => Key::Delete,
        "up" => Key::UpArrow,
        "down" => Key::DownArrow,
        "left" => Key::LeftArrow,
        "right" => Key::RightArrow,
        "home" => Key::Home,
        "end" => Key::End,
        "pageup" => Key::PageUp,
        "pagedown" => Key::PageDown,
        "f1" => Key::F1,
        "f2" => Key::F2,
        "f3" => Key::F3,
        "f4" => Key::F4,
        "f5" => Key::F5,
        "f6" => Key::F6,
        "f7" => Key::F7,
        "f8" => Key::F8,
        "f9" => Key::F9,
        "f10" => Key::F10,
        "f11" => Key::F11,
        "f12" => Key::F12,
        x if x.chars().count() == 1 => Key::Unicode(x.chars().next().unwrap()),
        _ => return None,
    })
}

fn new_enigo() -> Result<Enigo, String> {
    Enigo::new(&Settings::default()).map_err(|e| e.to_string())
}

// "w", "ctrl+c", "shift+w": натиснути, потримати hold_ms, відпустити
fn press_combo(spec: &str, hold_ms: u64) -> Result<(), String> {
    let keys = spec
        .split('+')
        .map(|p| parse_key(p).ok_or(format!("невідома клавіша: {p}")))
        .collect::<Result<Vec<_>, _>>()?;
    let mut e = new_enigo()?;
    for k in &keys {
        e.key(k.clone(), Direction::Press).map_err(|x| x.to_string())?;
    }
    std::thread::sleep(Duration::from_millis(hold_ms.max(40)));
    for k in keys.iter().rev() {
        e.key(k.clone(), Direction::Release).map_err(|x| x.to_string())?;
    }
    Ok(())
}

fn mouse_move(dx: i32, dy: i32) -> Result<(), String> {
    new_enigo()?
        .move_mouse(dx, dy, Coordinate::Rel)
        .map_err(|e| e.to_string())
}

fn mouse_click(b: &str, hold_ms: u64) -> Result<(), String> {
    let btn = match b {
        "l" => Button::Left,
        "r" => Button::Right,
        "m" => Button::Middle,
        _ => return Err("кнопка: l, r або m".into()),
    };
    let mut e = new_enigo()?;
    e.button(btn.clone(), Direction::Press).map_err(|x| x.to_string())?;
    std::thread::sleep(Duration::from_millis(hold_ms.max(40)));
    e.button(btn, Direction::Release).map_err(|x| x.to_string())
}

fn scroll(n: i32) -> Result<(), String> {
    new_enigo()?.scroll(n, Axis::Vertical).map_err(|e| e.to_string())
}

fn panel(c: &CtlState) -> (String, Kb) {
    let k = |label: &str, key: &str| Btn::callback(label.to_string(), format!("k:{key}"));
    let hold = if c.hold_ms == 0 { "тап".to_string() } else { format!("{} с", c.hold_ms as f64 / 1000.0) };
    let rows = vec![
        vec![k("Q", "q"), k("W", "w"), k("E", "e"), k("R", "r")],
        vec![k("A", "a"), k("S", "s"), k("D", "d"), k("F", "f")],
        vec![k("⬅️", "left"), k("⬆️", "up"), k("⬇️", "down"), k("➡️", "right")],
        vec![k("Space", "space"), k("Shift", "shift"), k("Ctrl", "ctrl"), k("Tab", "tab")],
        vec![k("Enter", "enter"), k("Esc", "esc"), k("Alt", "alt"), k("⌫", "backspace")],
        vec![
            Btn::callback("🖱◀️", "m:l"),
            Btn::callback("🖱🔼", "m:u"),
            Btn::callback("🖱🔽", "m:d"),
            Btn::callback("🖱▶️", "m:r"),
        ],
        vec![
            Btn::callback("ЛКМ", "c:l"),
            Btn::callback("ПКМ", "c:r"),
            Btn::callback("СКМ", "c:m"),
            Btn::callback("🔼", "w:u"),
            Btn::callback("🔽", "w:d"),
        ],
        vec![
            Btn::callback(format!("⏱ Утримання: {hold}"), "t"),
            Btn::callback(format!("🎯 Крок миші: {} px", c.step), "z"),
        ],
        vec![
            Btn::callback("🔄 Оновити зображення", "r"),
            Btn::callback(format!("⏳ Затримка: {} с", c.delay_ms as f64 / 1000.0), "y"),
        ],
        vec![Btn::callback("🏠 Меню", "a:menu")],
    ];
    (
        "🎮 Керування ПК\nУтримання клавіші/кнопки: ".to_string() + &hold + &format!(" · крок миші: {} px · #{}", c.step, c.n),
        Kb::new(rows),
    )
}

#[derive(BotCommands, Clone)]
#[command(rename_rule = "lowercase", description = "Команди:")]
enum Cmd {
    #[command(description = "список команд")]
    Help,
    #[command(description = "список команд")]
    Start,
    #[command(description = "головне меню з кнопками")]
    Menu,
    #[command(description = "вимкнути ПК")]
    Shutdown,
    #[command(description = "перезавантажити ПК")]
    Reboot,
    #[command(description = "заблокувати екран")]
    Lock,
    #[command(description = "режим сну")]
    Sleep,
    #[command(description = "скріншот екрана (з кнопкою оновлення)")]
    Screenshot,
    #[command(description = "файловий менеджер: /files [шлях]")]
    Files(String),
    #[command(description = "панель клавіатури й миші")]
    Keys,
    #[command(rename = "key", description = "натиснути клавішу: /key w 2000 або /key ctrl+c")]
    Hk(String),
    #[command(description = "надрукувати текст: /type привіт")]
    Type(String),
    #[command(description = "рух миші: /move 100 -50")]
    Move(String),
    #[command(description = "клік: /click l | r | m")]
    Click(String),
    #[command(description = "виконати команду: /sh <команда>")]
    Sh(String),
}

fn run(cmd: &str) -> String {
    #[cfg(windows)]
    let out = Command::new("cmd").args(["/C", cmd]).output();
    #[cfg(not(windows))]
    let out = Command::new("sh").args(["-c", cmd]).output();

    match out {
        Ok(o) => {
            let mut s = String::from_utf8_lossy(&o.stdout).to_string();
            s.push_str(&String::from_utf8_lossy(&o.stderr));
            let s = s.trim();
            if s.is_empty() {
                "✅ Виконано (без виводу)".into()
            } else {
                s.chars().take(4000).collect()
            }
        }
        Err(e) => format!("❌ Помилка: {e}"),
    }
}

fn system_cmd(name: &str) -> &'static str {
    #[cfg(windows)]
    return match name {
        "shutdown" => "shutdown /s /t 0",
        "reboot" => "shutdown /r /t 0",
        "lock" => "rundll32.exe user32.dll,LockWorkStation",
        _ => "rundll32.exe powrprof.dll,SetSuspendState 0,1,0",
    };
    #[cfg(not(windows))]
    return match name {
        "shutdown" => "systemctl poweroff",
        "reboot" => "systemctl reboot",
        "lock" => "loginctl lock-session",
        _ => "systemctl suspend",
    };
}

// Допоміжний трейт: різні версії xcap повертають або число, або Result
trait Off {
    fn off(self) -> i32;
}
impl Off for i32 {
    fn off(self) -> i32 {
        self
    }
}
impl Off for u32 {
    fn off(self) -> i32 {
        self as i32
    }
}
impl<E> Off for Result<i32, E> {
    fn off(self) -> i32 {
        self.unwrap_or(0)
    }
}
impl<E> Off for Result<u32, E> {
    fn off(self) -> i32 {
        self.map(|v| v as i32).unwrap_or(0)
    }
}

// Вигляд стрілки курсора (# — контур, . — заливка)
const ARROW: [&str; 16] = [
    "#          ",
    "##         ",
    "#.#        ",
    "#..#       ",
    "#...#      ",
    "#....#     ",
    "#.....#    ",
    "#......#   ",
    "#.......#  ",
    "#........# ",
    "#.....#####",
    "#..#..#    ",
    "#.# #..#   ",
    "##   #..#  ",
    "#     #..# ",
    "       ##  ",
];

// Скріншот монітора, на якому зараз курсор, з намальованим курсором
fn screenshot() -> Result<PathBuf, String> {
    let monitors = xcap::Monitor::all().map_err(|e| e.to_string())?;
    let cursor = new_enigo().ok().and_then(|e| e.location().ok());
    let m = cursor
        .and_then(|(cx, cy)| {
            monitors.iter().find(|m| {
                let (x, y) = (m.x().off(), m.y().off());
                let (w, h) = (m.width().off(), m.height().off());
                cx >= x && cx < x + w && cy >= y && cy < y + h
            })
        })
        .or_else(|| monitors.first())
        .ok_or("монітор не знайдено")?;

    let mut img = m.capture_image().map_err(|e| e.to_string())?;

    if let Some((cx, cy)) = cursor {
        let (px, py) = (cx - m.x().off(), cy - m.y().off());
        let (w, h) = (img.width() as i32, img.height() as i32);
        let mut put = |x: i32, y: i32, c: [u8; 4]| {
            if x >= 0 && y >= 0 && x < w && y < h {
                img.get_pixel_mut(x as u32, y as u32).0 = c;
            }
        };
        // червоне кільце навколо вістря, щоб курсор було легко знайти
        for dy in -20i32..=20 {
            for dx in -20i32..=20 {
                let d2 = dx * dx + dy * dy;
                if (14 * 14..=19 * 19).contains(&d2) {
                    put(px + dx, py + dy, [255, 40, 40, 255]);
                }
            }
        }
        // стрілка (збільшена вдвічі)
        for (ry, row) in ARROW.iter().enumerate() {
            for (rx, ch) in row.chars().enumerate() {
                let c = match ch {
                    '#' => [0, 0, 0, 255],
                    '.' => [255, 255, 255, 255],
                    _ => continue,
                };
                for sy in 0..2 {
                    for sx in 0..2 {
                        put(px + rx as i32 * 2 + sx, py + ry as i32 * 2 + sy, c);
                    }
                }
            }
        }
    }

    // Зменшуємо зображення, якщо воно надто велике: менше даних їде в мережу,
    // швидше кодується і швидше доходить до Telegram
    const MAX_SIDE: u32 = 1280;
    if img.width() > MAX_SIDE || img.height() > MAX_SIDE {
        let scale = MAX_SIDE as f32 / img.width().max(img.height()) as f32;
        let nw = ((img.width() as f32 * scale).round() as u32).max(1);
        let nh = ((img.height() as f32 * scale).round() as u32).max(1);
        img = image::imageops::resize(&img, nw, nh, image::imageops::FilterType::Triangle);
    }

    let path = env::temp_dir().join("pc_bot_shot.png");
    img.save(&path).map_err(|e| e.to_string())?;
    Ok(path)
}

fn refresh_kb() -> Kb {
    Kb::new([[Btn::callback("🔄 Оновити", "s"), Btn::callback("🏠 Меню", "a:menu")]])
}

// Запуск / відкриття файлу на ПК
fn open_file(p: &Path) -> Result<(), String> {
    #[cfg(windows)]
    let r = Command::new("explorer").arg(p).spawn();
    #[cfg(target_os = "macos")]
    let r = Command::new("open").arg(p).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let r = Command::new("xdg-open").arg(p).spawn();
    r.map(|_| ()).map_err(|e| e.to_string())
}

// Рекурсивне копіювання файлу або папки
fn copy_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    if src.is_dir() {
        std::fs::create_dir_all(dst).map_err(|e| e.to_string())?;
        for entry in std::fs::read_dir(src).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let s = entry.path();
            let d = dst.join(entry.file_name());
            if entry.file_type().map_err(|e| e.to_string())?.is_dir() {
                copy_recursive(&s, &d)?;
            } else {
                std::fs::copy(&s, &d).map_err(|e| e.to_string())?;
            }
        }
    } else {
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::copy(src, dst).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn remove_path(p: &Path) -> Result<(), String> {
    if p.is_dir() {
        std::fs::remove_dir_all(p)
    } else {
        std::fs::remove_file(p)
    }
    .map_err(|e| e.to_string())
}

// Копіювати або перемістити (cut = true — перемістити, працює й між різними дисками)
fn move_or_copy(src: &Path, dst: &Path, cut: bool) -> Result<(), String> {
    if dst.exists() {
        return Err("З такою назвою вже щось є в цій папці".into());
    }
    if cut {
        if std::fs::rename(src, dst).is_ok() {
            return Ok(());
        }
        // rename не спрацював (різні диски) — копіюємо і видаляємо джерело
        copy_recursive(src, dst)?;
        remove_path(src)?;
        Ok(())
    } else {
        copy_recursive(src, dst)
    }
}

fn list_dir(path: &Path, page: usize, paths: &Paths, clip_set: bool) -> (String, Kb) {
    const PAGE: usize = 15;
    let mut entries: Vec<(String, PathBuf, bool)> = match std::fs::read_dir(path) {
        Ok(rd) => rd
            .flatten()
            .map(|e| {
                let p = e.path();
                let d = p.is_dir();
                (e.file_name().to_string_lossy().to_string(), p, d)
            })
            .collect(),
        Err(e) => {
            let mut rows = vec![];
            if let Some(par) = path.parent() {
                rows.push(vec![Btn::callback("⬆️ Вгору", format!("d:{}", reg(paths, par.to_path_buf())))]);
            }
            return (format!("❌ {}: {e}", path.display()), Kb::new(rows));
        }
    };
    // спочатку папки, потім файли, за алфавітом
    entries.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.to_lowercase().cmp(&b.0.to_lowercase())));

    let total = entries.len();
    let pages = total.div_ceil(PAGE).max(1);
    let page = page.min(pages - 1);
    let mut rows: Vec<Vec<Btn>> = vec![];

    for (name, p, is_dir) in entries.into_iter().skip(page * PAGE).take(PAGE) {
        let id = reg(paths, p);
        let label: String = name.chars().take(40).collect();
        let (icon, prefix) = if is_dir { ("📁", "d") } else { ("📄", "f") };
        rows.push(vec![Btn::callback(format!("{icon} {label}"), format!("{prefix}:{id}"))]);
    }

    let here = reg(paths, path.to_path_buf());
    let mut nav = vec![];
    if page > 0 {
        nav.push(Btn::callback("⬅️", format!("p:{here}:{}", page - 1)));
    }
    if let Some(par) = path.parent() {
        nav.push(Btn::callback("⬆️ Вгору", format!("d:{}", reg(paths, par.to_path_buf()))));
    }
    if page + 1 < pages {
        nav.push(Btn::callback("➡️", format!("p:{here}:{}", page + 1)));
    }
    if !nav.is_empty() {
        rows.push(nav);
    }

    #[cfg(windows)]
    {
        let drives: Vec<Btn> = ('A'..='Z')
            .filter(|c| Path::new(&format!("{c}:\\")).exists())
            .map(|c| Btn::callback(format!("💽 {c}:"), format!("d:{}", reg(paths, PathBuf::from(format!("{c}:\\"))))))
            .collect();
        for chunk in drives.chunks(4) {
            rows.push(chunk.to_vec());
        }
    }

    rows.push(vec![
        Btn::callback("📋 Копіювати цю папку", format!("cp:{here}")),
        Btn::callback("✂️ Вирізати цю папку", format!("cu:{here}")),
    ]);
    if clip_set {
        rows.push(vec![Btn::callback("📥 Вставити сюди", format!("pa:{here}"))]);
    }

    rows.push(vec![Btn::callback("🏠 Меню", "a:menu")]);

    (
        format!("📂 {}\nЕлементів: {total} · сторінка {}/{pages}", path.display(), page + 1),
        Kb::new(rows),
    )
}

fn home_dir() -> PathBuf {
    env::var("USERPROFILE")
        .or_else(|_| env::var("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
}

// Друк тексту через буфер обміну (працює з будь-якою розкладкою й кирилицею)
fn type_text(text: &str) -> Result<(), String> {
    let mut cb = arboard::Clipboard::new().map_err(|e| e.to_string())?;
    cb.set_text(text.to_string()).map_err(|e| e.to_string())?;
    std::thread::sleep(Duration::from_millis(150));
    press_combo("ctrl+v", 50)?;
    std::thread::sleep(Duration::from_millis(250));
    Ok(())
}

// Надіслати панель керування разом зі свіжим скріншотом
async fn send_panel(bot: &Bot, chat: ChatId, ctl: &Ctl) -> ResponseResult<()> {
    let (text, kb) = {
        let mut c = ctl.lock().unwrap();
        c.n += 1;
        panel(&c)
    };
    match tokio::task::spawn_blocking(screenshot).await.unwrap() {
        Ok(p) => {
            bot.send_photo(chat, InputFile::file(p)).caption(text).reply_markup(kb).await?;
        }
        Err(e) => {
            bot.send_message(chat, format!("❌ {e}")).reply_markup(kb).await?;
        }
    }
    Ok(())
}

// Оновити скріншот у тому самому повідомленні (кнопки лишаються)
async fn show_panel(bot: &Bot, chat: ChatId, mid: MessageId, path: PathBuf, ctl: &Ctl) -> ResponseResult<()> {
    let (text, kb) = {
        let mut c = ctl.lock().unwrap();
        c.n += 1;
        panel(&c)
    };
    let media = InputMedia::Photo(InputMediaPhoto::new(InputFile::file(path.clone())).caption(text.clone()));
    match bot.edit_message_media(chat, mid, media).reply_markup(kb.clone()).await {
        Ok(_) => {}
        Err(e) if e.to_string().contains("not modified") => {}
        Err(_) => {
            bot.send_photo(chat, InputFile::file(path)).caption(text).reply_markup(kb).await?;
        }
    }
    Ok(())
}

fn menu() -> (String, Kb) {
    let b = |l: &str, d: &str| Btn::callback(l.to_string(), d.to_string());
    (
        "🏠 Головне меню".to_string(),
        Kb::new([
            vec![b("📸 Екран", "a:shot"), b("📁 Файли", "a:files")],
            vec![b("🎮 Клавіатура й миша", "a:keys")],
            vec![b("⌨️ Друкувати текст", "a:type"), b("💻 Термінал", "a:sh")],
            vec![b("📤 Файл на ПК", "a:up"), b("⚡ Живлення", "a:power")],
        ]),
    )
}

fn power_menu() -> (String, Kb) {
    let b = |l: &str, d: &str| Btn::callback(l.to_string(), d.to_string());
    (
        "⚡ Живлення ПК".to_string(),
        Kb::new([
            vec![b("🔒 Блокування", "a:do:lock"), b("😴 Сон", "a:ask:sleep")],
            vec![b("🔄 Перезавантажити", "a:ask:reboot"), b("⏻ Вимкнути", "a:ask:shutdown")],
            vec![b("🏠 Меню", "a:menu")],
        ]),
    )
}

fn again_kb(d: &str) -> Kb {
    Kb::new([[Btn::callback("🔁 Ще", d.to_string()), Btn::callback("🏠 Меню", "a:menu")]])
}

async fn on_text(bot: Bot, msg: Message, owner: Owner, ctl: Ctl) -> ResponseResult<()> {
    if msg.from.as_ref().map(|u| u.id.0) != Some(owner.0) {
        return Ok(());
    }
    let Some(text) = msg.text().map(|t| t.to_string()) else { return Ok(()) };
    let pending = {
        let mut c = ctl.lock().unwrap();
        c.pending.take()
    };
    let chat = msg.chat.id;
    match pending {
        Some(Pending::Type) => {
            let r = tokio::task::spawn_blocking(move || -> Result<PathBuf, String> {
                type_text(&text)?;
                std::thread::sleep(Duration::from_millis(300));
                screenshot()
            })
            .await
            .unwrap();
            match r {
                Ok(p) => {
                    bot.send_photo(chat, InputFile::file(p))
                        .caption("✅ Надруковано")
                        .reply_markup(again_kb("a:type"))
                        .await?;
                }
                Err(e) => {
                    bot.send_message(chat, format!("❌ {e}")).reply_markup(again_kb("a:type")).await?;
                }
            }
        }
        Some(Pending::Sh) => {
            let out = tokio::task::spawn_blocking(move || run(&text)).await.unwrap();
            bot.send_message(chat, out).reply_markup(again_kb("a:sh")).await?;
        }
        None => {
            let (t, kb) = menu();
            bot.send_message(chat, t).reply_markup(kb).await?;
        }
    }
    Ok(())
}

async fn on_cmd(bot: Bot, msg: Message, cmd: Cmd, owner: Owner, paths: Paths, ctl: Ctl, clip: Clip) -> ResponseResult<()> {
    if msg.from.as_ref().map(|u| u.id.0) != Some(owner.0) {
        return Ok(());
    }
    let chat = msg.chat.id;

    match cmd {
        Cmd::Help => {
            bot.send_message(chat, Cmd::descriptions().to_string()).await?;
        }
        Cmd::Start | Cmd::Menu => {
            let (t, kb) = menu();
            bot.send_message(chat, t).reply_markup(kb).await?;
        }
        Cmd::Screenshot => match tokio::task::spawn_blocking(screenshot).await.unwrap() {
            Ok(p) => {
                bot.send_photo(chat, InputFile::file(p)).reply_markup(refresh_kb()).await?;
            }
            Err(e) => {
                bot.send_message(chat, format!("❌ {e}")).await?;
            }
        },
        Cmd::Files(arg) => {
            let arg = arg.trim();
            let path = if arg.is_empty() { home_dir() } else { PathBuf::from(arg) };
            let clip_set = clip.lock().unwrap().is_some();
            let (text, kb) = list_dir(&path, 0, &paths, clip_set);
            bot.send_message(chat, text).reply_markup(kb).await?;
        }
        Cmd::Keys => {
            send_panel(&bot, chat, &ctl).await?;
        }
        Cmd::Hk(s) => {
            let mut it = s.split_whitespace();
            let spec = it.next().unwrap_or("").to_string();
            let ms: u64 = it.next().and_then(|x| x.parse().ok()).unwrap_or(0u64).min(60_000);
            let reply = if spec.is_empty() {
                "Використання: /key w 2000 (клавіша і мс утримання) або /key ctrl+c".to_string()
            } else {
                match tokio::task::spawn_blocking(move || press_combo(&spec, ms)).await.unwrap() {
                    Ok(_) => "✅".to_string(),
                    Err(e) => format!("❌ {e}"),
                }
            };
            bot.send_message(chat, reply).await?;
        }
        Cmd::Type(t) => {
            let r = tokio::task::spawn_blocking(move || {
                type_text(&t)
            })
            .await
            .unwrap();
            let reply = match r {
                Ok(_) => "✅".to_string(),
                Err(e) => format!("❌ {e}"),
            };
            bot.send_message(chat, reply).await?;
        }
        Cmd::Move(s) => {
            let n: Vec<i32> = s.split_whitespace().filter_map(|x| x.parse().ok()).collect();
            let reply = if n.len() != 2 {
                "Використання: /move 100 -50 (вправо/вниз — плюс)".to_string()
            } else {
                match tokio::task::spawn_blocking(move || mouse_move(n[0], n[1])).await.unwrap() {
                    Ok(_) => "✅".to_string(),
                    Err(e) => format!("❌ {e}"),
                }
            };
            bot.send_message(chat, reply).await?;
        }
        Cmd::Click(b) => {
            let b = if b.trim().is_empty() { "l".to_string() } else { b.trim().to_lowercase() };
            let r = tokio::task::spawn_blocking(move || mouse_click(&b, 0)).await.unwrap();
            let reply = match r {
                Ok(_) => "✅".to_string(),
                Err(e) => format!("❌ {e}"),
            };
            bot.send_message(chat, reply).await?;
        }
        Cmd::Sh(c) => {
            if c.trim().is_empty() {
                bot.send_message(chat, "Використання: /sh <команда>").await?;
            } else {
                let out = tokio::task::spawn_blocking(move || run(&c)).await.unwrap();
                bot.send_message(chat, out).await?;
            }
        }
        other => {
            let name = match other {
                Cmd::Shutdown => "shutdown",
                Cmd::Reboot => "reboot",
                Cmd::Lock => "lock",
                _ => "sleep",
            };
            bot.send_message(chat, format!("⏳ {name}...")).await?;
            let c = system_cmd(name);
            tokio::task::spawn_blocking(move || run(c)).await.unwrap();
        }
    }
    Ok(())
}

async fn on_callback(bot: Bot, q: CallbackQuery, owner: Owner, paths: Paths, ctl: Ctl, clip: Clip) -> ResponseResult<()> {
    if q.from.id.0 != owner.0 {
        return Ok(());
    }
    let Some(data) = q.data.clone() else { return Ok(()) };
    let Some(msg) = q.regular_message().cloned() else { return Ok(()) };
    let (chat, mid) = (msg.chat.id, msg.id);
    let parts: Vec<&str> = data.split(':').collect();

    // Оновити скріншот
    if parts[0] == "s" {
        match tokio::task::spawn_blocking(screenshot).await.unwrap() {
            Ok(p) => {
                let media = InputMedia::Photo(InputMediaPhoto::new(InputFile::file(p)));
                let _ = bot.edit_message_media(chat, mid, media).reply_markup(refresh_kb()).await;
                bot.answer_callback_query(q.id.clone()).await?;
            }
            Err(e) => {
                bot.answer_callback_query(q.id.clone()).text(format!("❌ {e}")).await?;
            }
        }
        return Ok(());
    }

    // Головне меню
    if parts[0] == "a" {
        let act = parts.get(1).copied().unwrap_or("");
        let arg = parts.get(2).copied().unwrap_or("").to_string();
        match act {
            "menu" => {
                ctl.lock().unwrap().pending = None;
                let (t, kb) = menu();
                if bot.edit_message_text(chat, mid, t.clone()).reply_markup(kb.clone()).await.is_err() {
                    bot.send_message(chat, t).reply_markup(kb).await?;
                }
            }
            "shot" => match tokio::task::spawn_blocking(screenshot).await.unwrap() {
                Ok(p) => {
                    bot.send_photo(chat, InputFile::file(p)).reply_markup(refresh_kb()).await?;
                }
                Err(e) => {
                    bot.send_message(chat, format!("❌ {e}")).await?;
                }
            },
            "files" => {
                let clip_set = clip.lock().unwrap().is_some();
                let (t, kb) = list_dir(&home_dir(), 0, &paths, clip_set);
                bot.send_message(chat, t).reply_markup(kb).await?;
            }
            "keys" => {
                send_panel(&bot, chat, &ctl).await?;
            }
            "type" => {
                ctl.lock().unwrap().pending = Some(Pending::Type);
                bot.send_message(chat, "⌨️ Надішли текст. Він надрукується в активне вікно на ПК (спочатку клікни в потрібне поле через 🎮).").await?;
            }
            "sh" => {
                ctl.lock().unwrap().pending = Some(Pending::Sh);
                bot.send_message(chat, "💻 Надішли команду для терміналу.").await?;
            }
            "up" => {
                bot.send_message(chat, "📤 Просто надішли мені файл (скріпка → Файл), він збережеться в папку Завантаження на ПК.").await?;
            }
            "power" => {
                let (t, kb) = power_menu();
                let _ = bot.edit_message_text(chat, mid, t).reply_markup(kb).await;
            }
            "ask" => {
                let what = match arg.as_str() {
                    "shutdown" => "вимкнути ПК",
                    "reboot" => "перезавантажити ПК",
                    _ => "перевести ПК в сон",
                };
                let kb = Kb::new([[
                    Btn::callback("✅ Так", format!("a:do:{arg}")),
                    Btn::callback("❌ Ні", "a:power"),
                ]]);
                let _ = bot.edit_message_text(chat, mid, format!("⚠️ Точно {what}?")).reply_markup(kb).await;
            }
            "do" => {
                if matches!(arg.as_str(), "shutdown" | "reboot" | "lock" | "sleep") {
                    bot.send_message(chat, format!("⏳ {arg}...")).await?;
                    let c = system_cmd(&arg);
                    tokio::task::spawn_blocking(move || run(c)).await.unwrap();
                }
            }
            _ => {}
        }
        bot.answer_callback_query(q.id.clone()).await?;
        return Ok(());
    }

    // Панель клавіатури й миші: після кожної дії оновлюємо скріншот у цьому ж повідомленні
    if matches!(parts[0], "k" | "m" | "c" | "w" | "t" | "z" | "y" | "r") {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        let kind = parts[0].to_string();

        if matches!(kind.as_str(), "t" | "z" | "y" | "r") {
            {
                let mut c = ctl.lock().unwrap();
                if kind == "t" {
                    c.hold_ms = match c.hold_ms {
                        0 => 500,
                        500 => 1000,
                        1000 => 2000,
                        _ => 0,
                    };
                } else if kind == "z" {
                    c.step = match c.step {
                        10 => 50,
                        50 => 200,
                        _ => 10,
                    };
                } else if kind == "y" {
                    c.delay_ms = match c.delay_ms {
                        300 => 600,
                        600 => 1000,
                        1000 => 1500,
                        1500 => 2500,
                        _ => 300,
                    };
                }
            }
            match tokio::task::spawn_blocking(screenshot).await.unwrap() {
                Ok(p) => show_panel(&bot, chat, mid, p, &ctl).await?,
                Err(e) => {
                    bot.send_message(chat, format!("❌ {e}")).await?;
                }
            }
            return Ok(());
        }

        let (hold, step, delay) = {
            let c = ctl.lock().unwrap();
            (c.hold_ms, c.step, c.delay_ms)
        };
        let arg = parts.get(1).copied().unwrap_or("").to_string();
        let res = tokio::task::spawn_blocking(move || -> Result<PathBuf, String> {
            let r: Result<(), String> = match kind.as_str() {
                "k" => press_combo(&arg, hold),
                "m" => {
                    let (dx, dy) = match arg.as_str() {
                        "l" => (-step, 0),
                        "r" => (step, 0),
                        "u" => (0, -step),
                        _ => (0, step),
                    };
                    mouse_move(dx, dy)
                }
                "c" => mouse_click(&arg, hold),
                _ => scroll(if arg == "u" { -3 } else { 3 }),
            };
            r?;
            std::thread::sleep(Duration::from_millis(delay));
            screenshot()
        })
        .await
        .unwrap();
        match res {
            Ok(p) => show_panel(&bot, chat, mid, p, &ctl).await?,
            Err(e) => {
                bot.send_message(chat, format!("❌ {e}")).await?;
            }
        }
        return Ok(());
    }

    let id: usize = parts.get(1).and_then(|s| s.parse().ok()).unwrap_or(usize::MAX);
    let Some(path) = get(&paths, id) else {
        bot.answer_callback_query(q.id.clone()).text("Кнопка застаріла, виконай /files знову").await?;
        return Ok(());
    };

    match parts[0] {
        // відкрити папку
        "d" => {
            let clip_set = clip.lock().unwrap().is_some();
            let (text, kb) = list_dir(&path, 0, &paths, clip_set);
            bot.edit_message_text(chat, mid, text).reply_markup(kb).await?;
            bot.answer_callback_query(q.id.clone()).await?;
        }
        // інша сторінка папки
        "p" => {
            let page = parts.get(2).and_then(|s| s.parse().ok()).unwrap_or(0);
            let clip_set = clip.lock().unwrap().is_some();
            let (text, kb) = list_dir(&path, page, &paths, clip_set);
            bot.edit_message_text(chat, mid, text).reply_markup(kb).await?;
            bot.answer_callback_query(q.id.clone()).await?;
        }
        // меню файлу
        "f" => {
            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            let mut rows = vec![
                vec![
                    Btn::callback("▶️ Запустити", format!("o:{id}")),
                    Btn::callback("⬇️ Завантажити", format!("g:{id}")),
                ],
                vec![
                    Btn::callback("📋 Копіювати", format!("cp:{id}")),
                    Btn::callback("✂️ Вирізати", format!("cu:{id}")),
                ],
            ];
            if let Some(par) = path.parent() {
                rows.push(vec![Btn::callback("⬅️ Назад", format!("d:{}", reg(&paths, par.to_path_buf())))]);
            }
            let text = format!("📄 {}\nРозмір: {:.2} МБ", path.display(), size as f64 / 1_048_576.0);
            bot.edit_message_text(chat, mid, text).reply_markup(Kb::new(rows)).await?;
            bot.answer_callback_query(q.id.clone()).await?;
        }
        // запуск файлу
        "o" => {
            let p = path.clone();
            let res = tokio::task::spawn_blocking(move || open_file(&p)).await.unwrap();
            let t = match res {
                Ok(_) => "▶️ Запущено".to_string(),
                Err(e) => format!("❌ {e}"),
            };
            bot.answer_callback_query(q.id.clone()).text(t).show_alert(false).await?;
        }
        // завантажити файл у чат (до 50 МБ — ліміт Telegram для ботів)
        "g" => {
            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            if size > 50 * 1024 * 1024 {
                bot.answer_callback_query(q.id.clone()).text("❌ Файл більший за 50 МБ").await?;
            } else {
                bot.answer_callback_query(q.id.clone()).text("⏳ Надсилаю...").await?;
                bot.send_document(chat, InputFile::file(path)).await?;
            }
        }
        // покласти файл/папку в буфер для копіювання
        "cp" => {
            *clip.lock().unwrap() = Some((path.clone(), false));
            let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            bot.answer_callback_query(q.id.clone()).text(format!("📋 Скопійовано: {name}\nВідкрий потрібну папку і натисни «📥 Вставити сюди»")).await?;
        }
        // покласти файл/папку в буфер для переміщення
        "cu" => {
            *clip.lock().unwrap() = Some((path.clone(), true));
            let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            bot.answer_callback_query(q.id.clone()).text(format!("✂️ Вирізано: {name}\nВідкрий потрібну папку і натисни «📥 Вставити сюди»")).await?;
        }
        // вставити в поточну папку (копія або переміщення, можна між дисками)
        "pa" => {
            let taken = clip.lock().unwrap().clone();
            let Some((src, cut)) = taken else {
                bot.answer_callback_query(q.id.clone()).text("Буфер порожній").await?;
                return Ok(());
            };
            let dest_dir = path.clone();
            let Some(fname) = src.file_name().map(|n| n.to_os_string()) else {
                bot.answer_callback_query(q.id.clone()).text("❌ Некоректний шлях").await?;
                return Ok(());
            };
            let dest = dest_dir.join(&fname);
            if dest == src {
                bot.answer_callback_query(q.id.clone()).text("Вже тут").await?;
                return Ok(());
            }
            if src.is_dir() && dest_dir.starts_with(&src) {
                bot.answer_callback_query(q.id.clone())
                    .text("❌ Не можна вставити папку саму в себе")
                    .await?;
                return Ok(());
            }
            let (src2, dest2) = (src.clone(), dest.clone());
            let res = tokio::task::spawn_blocking(move || move_or_copy(&src2, &dest2, cut)).await.unwrap();
            match res {
                Ok(_) => {
                    if cut {
                        *clip.lock().unwrap() = None;
                    }
                    let clip_set = clip.lock().unwrap().is_some();
                    let (text, kb) = list_dir(&dest_dir, 0, &paths, clip_set);
                    bot.edit_message_text(chat, mid, text).reply_markup(kb).await?;
                    bot.answer_callback_query(q.id.clone()).text("✅ Готово").await?;
                }
                Err(e) => {
                    bot.answer_callback_query(q.id.clone()).text(format!("❌ {e}")).await?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

async fn on_file(bot: Bot, msg: Message, owner: Owner) -> ResponseResult<()> {
    if msg.from.as_ref().map(|u| u.id.0) != Some(owner.0) {
        return Ok(());
    }
    let Some(doc) = msg.document() else { return Ok(()) };

    let name = doc.file_name.clone().unwrap_or_else(|| "file".to_string());
    let name = Path::new(&name)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());

    let dir = home_dir().join("Downloads");
    let _ = std::fs::create_dir_all(&dir);
    let dest = dir.join(&name);

    let file = bot.get_file(doc.file.id.clone()).await?;
    let mut dst = tokio::fs::File::create(&dest).await?;
    bot.download_file(&file.path, &mut dst).await?;

    bot.send_message(msg.chat.id, format!("✅ Збережено: {}", dest.display())).await?;
    Ok(())
}

#[tokio::main]
async fn main() {
    // ВСТАВ СВІЙ ТОКЕН між лапками:
    let token = "тут токен бота".to_string();
    // ВСТАВ СВІЙ TELEGRAM ID (лише цифри, без лапок):
    let owner: u64 = айді ака тг;

    let bot = Bot::new(token);
    let paths: Paths = Arc::new(Mutex::new(PathsReg::default()));
    let ctl: Ctl = Arc::new(Mutex::new(CtlState { hold_ms: 500, step: 50, delay_ms: 1000, pending: None, n: 0 }));
    let clip: Clip = Arc::new(Mutex::new(None));

    let handler = dptree::entry()
        .branch(Update::filter_message().filter_command::<Cmd>().endpoint(on_cmd))
        .branch(Update::filter_callback_query().endpoint(on_callback))
        .branch(Update::filter_message().filter(|m: Message| m.document().is_some()).endpoint(on_file))
        .branch(
            Update::filter_message()
                .filter(|m: Message| m.text().map_or(false, |t| !t.starts_with('/')))
                .endpoint(on_text),
        );

    println!("Бот запущено");

    // Повідомити власнику, що ПК увімкнено й бот на зв'язку
    let name = env::var("COMPUTERNAME")
        .or_else(|_| env::var("HOSTNAME"))
        .unwrap_or_else(|_| "ПК".to_string());
    let hello = bot.send_message(
        ChatId(owner as i64),
        format!("🟢 {name} увімкнено, бот на зв'язку.\n\n/menu — головне меню"),
    );
    if let Err(e) = hello.await {
        eprintln!("Не вдалося надіслати привітання: {e}");
    }

    Dispatcher::builder(bot, handler)
        .dependencies(dptree::deps![Owner(owner), paths, ctl, clip])
        .enable_ctrlc_handler()
        .build()
        .dispatch()
        .await;
}
