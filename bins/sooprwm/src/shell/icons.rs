//! Resolve desktop entries and decode installed icons off the render thread.
//! One short-lived worker per batch of missing names, no catalog daemon.
use std::{
    env,
    ffi::{CString, c_char, c_void},
    fs,
    path::{Path, PathBuf},
};

use super::dock::{Icon, app_key, key, valid_id};
use crate::render::native::Sprite;
use crate::state::State;
use ahash::AHashMap;
use calloop::{LoopHandle, channel};

pub fn utility(name: &str) -> bool {
    let id = key(name);
    id.starts_with("soopr-") || id == "soopy"
}

#[derive(Default)]
pub struct Icons {
    entries: AHashMap<String, Entry>,
    loading: bool,
}

#[derive(Default)]
struct Entry {
    desktop: Option<PathBuf>,
    buffer: Option<Sprite>,
    light: Option<Sprite>,
}

impl Icons {
    pub fn icon(&self, name: &str, dark: bool) -> Option<&Sprite> {
        let entry = self.entries.get(name)?;
        if !dark && entry.light.is_some() {
            return entry.light.as_ref();
        }
        entry.buffer.as_ref()
    }

    pub fn launch(&self, name: &str) -> Option<Vec<String>> {
        if !valid_id(name) {
            return None;
        }
        if utility(name) {
            return Some(vec![key(name)]);
        }
        if let Some(path) = self.entries.get(name).and_then(|e| e.desktop.as_ref()) {
            return Some(vec![
                "gio".into(),
                "launch".into(),
                path.to_string_lossy().into_owned(),
            ]);
        }
        let program = name.strip_suffix(".desktop").unwrap_or(name).to_owned();
        Some(vec![program])
    }

    pub fn sync(&mut self, apps: &[Icon], handle: &LoopHandle<'static, State>) {
        if self.loading {
            return;
        }
        self.entries
            .retain(|name, _| apps.iter().any(|a| &a.app.name == name));
        let names: Vec<_> = apps
            .iter()
            .filter(|a| {
                !utility(&a.app.name)
                    && valid_id(&a.app.name)
                    && !self.entries.contains_key(&a.app.name)
            })
            .map(|a| a.app.name.clone())
            .collect();
        if names.is_empty() {
            return;
        }
        type IconData = (String, Option<PathBuf>, Option<Pixels>, bool);
        let (tx, rx) = channel::channel::<IconData>();
        if handle
            .insert_source(rx, |event, (), state| match event {
                channel::Event::Msg((name, desktop, pixels, symbolic)) => {
                    if !state.core.config.dock.active() {
                        return;
                    }
                    let mut light = None;
                    let buffer = pixels.map(|(mut rgba, size)| {
                        let original = Sprite::new(&rgba, size);
                        if symbolic {
                            tint_light(&mut rgba);
                            light = Some(Sprite::new(&rgba, size));
                        }
                        original
                    });
                    state.core.icons.entries.insert(
                        name,
                        Entry {
                            desktop,
                            buffer,
                            light,
                        },
                    );
                }
                channel::Event::Closed => {
                    state.core.icons.loading = false;
                    state.core.native.icons_loaded();
                    state.schedule_all_outputs_redraw();
                }
            })
            .is_err()
        {
            return;
        }
        self.loading = std::thread::Builder::new()
            .name("soopr-icons".into())
            .spawn(move || {
                let dirs = data_dirs();
                let catalog = catalog(&dirs);
                for name in names {
                    let id = key(&name);
                    let desktop = catalog.get(&id);
                    let icon = desktop.and_then(|d| d.1.as_deref()).unwrap_or(&id);
                    let custom = if app_key(&name) == "kitty" {
                        env::current_exe()
                            .ok()
                            .and_then(|exe| kitty_asset(&exe))
                            .and_then(|path| decode(&path, 256))
                    } else {
                        None
                    };
                    let symbolic = custom.is_some();
                    let pixels = custom
                        .or_else(|| find_icon(&dirs, icon).and_then(|path| decode(&path, 112)));
                    if tx
                        .send((name, desktop.map(|d| d.0.clone()), pixels, symbolic))
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .is_ok();
    }
}

fn kitty_asset(exe: &Path) -> Option<PathBuf> {
    let dir = exe.parent()?;
    let installed = dir.parent()?.join("share/soopr/branding/soopr-kitty.svg");
    if installed.is_file() {
        return Some(installed);
    }
    let target = dir.ancestors().take(3).find(|d| d.ends_with("target"))?;
    let source = target.parent()?.join("assets/branding/soopr-kitty.svg");
    source.is_file().then_some(source)
}

// Premultiplied BGRA. Keep the SVG's alpha, including antialiased edges.
fn tint_light(pixels: &mut [u8]) {
    for [b, g, r, a] in pixels.as_chunks_mut::<4>().0 {
        let component = |c: u16| (c * u16::from(*a) / 255) as u8;
        *b = component(69);
        *g = component(47);
        *r = component(38);
    }
}

fn data_dirs() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(home) = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|v| PathBuf::from(v).join(".local/share")))
    {
        roots.push(home.clone());
        roots.push(home.join("flatpak/exports/share"));
    }
    roots.extend(env::split_paths(
        &env::var_os("XDG_DATA_DIRS").unwrap_or_else(|| "/usr/local/share:/usr/share".into()),
    ));
    roots.push("/var/lib/flatpak/exports/share".into());
    roots.retain(|d| d.is_absolute() && d.is_dir());
    roots
}

fn catalog(dirs: &[PathBuf]) -> AHashMap<String, (PathBuf, Option<String>)> {
    let mut entries = AHashMap::new();
    let mut aliases = Vec::new();
    let mut seen = ahash::AHashSet::new();
    for root in dirs {
        let Ok(files) = fs::read_dir(root.join("applications")) else {
            continue;
        };
        for file in files.flatten() {
            let path = file.path();
            let Some(stem) = path
                .file_name()
                .and_then(|s| s.to_str())
                .and_then(|s| s.strip_suffix(".desktop"))
            else {
                continue;
            };
            let id = key(stem);
            if !seen.insert(id.clone()) || !path.is_file() {
                continue;
            }
            let Ok(contents) = fs::read_to_string(&path) else {
                continue;
            };
            let fields = contents
                .lines()
                .map(str::trim)
                .skip_while(|line| *line != "[Desktop Entry]")
                .skip(1)
                .take_while(|s| !s.starts_with('['));
            let field = |name: &str| {
                fields
                    .clone()
                    .find_map(|s| s.strip_prefix(name))
                    .map(str::trim)
            };
            if field("Hidden=") == Some("true") || field("Type=") != Some("Application") {
                continue;
            }
            let executable = field("Exec=")
                .and_then(|v| v.split_whitespace().next())
                .and_then(|v| v.rsplit('/').next());
            for alias in [
                field("StartupWMClass="),
                executable,
                field("Name="),
                id.rsplit('.').next(),
            ]
            .into_iter()
            .flatten()
            {
                if alias != "env" && alias != "flatpak" {
                    aliases.push((key(alias), id.clone()));
                }
            }
            entries.insert(id, (path, field("Icon=").map(str::to_owned)));
        }
    }
    for (alias, id) in aliases {
        if let Some(entry) = entries.get(&id).cloned() {
            entries.entry(alias).or_insert(entry);
        }
    }
    entries
}

fn find_icon(dirs: &[PathBuf], name: &str) -> Option<PathBuf> {
    if Path::new(name).is_absolute() {
        return Some(name.into());
    }
    if !valid_id(name) {
        return None;
    }
    for root in dirs {
        for theme in ["hicolor", "Adwaita", "breeze"] {
            let base = root.join("icons").join(theme);
            if !base.is_dir() {
                continue;
            }
            for dir in [
                "128x128/apps",
                "256x256/apps",
                "scalable/apps",
                "96x96/apps",
                "64x64/apps",
                "48x48/apps",
                "512x512/apps",
                "apps/48",
                "32x32/apps",
            ] {
                for suffix in ["png", "svg"] {
                    let path = base.join(dir).join(format!("{name}.{suffix}"));
                    if path.is_file() {
                        return Some(path);
                    }
                }
            }
        }
        for suffix in ["png", "svg", "xpm"] {
            let path = root.join("pixmaps").join(format!("{name}.{suffix}"));
            if path.is_file() {
                return Some(path);
            }
        }
    }
    None
}

#[link(name = "gdk_pixbuf-2.0")]
unsafe extern "C" {
    fn gdk_pixbuf_new_from_file_at_scale(
        path: *const c_char,
        w: i32,
        h: i32,
        preserve: i32,
        error: *mut *mut c_void,
    ) -> *mut c_void;
    fn gdk_pixbuf_get_width(p: *mut c_void) -> i32;
    fn gdk_pixbuf_get_height(p: *mut c_void) -> i32;
    fn gdk_pixbuf_get_rowstride(p: *mut c_void) -> i32;
    fn gdk_pixbuf_get_n_channels(p: *mut c_void) -> i32;
    fn gdk_pixbuf_get_pixels_with_length(p: *mut c_void, len: *mut u32) -> *mut u8;
    fn g_object_unref(p: *mut c_void);
}

type Pixels = (Vec<u8>, (i32, i32));

fn decode(path: &Path, size: i32) -> Option<Pixels> {
    let path = CString::new(path.as_os_str().as_encoded_bytes()).ok()?;
    // SAFETY: The filename is terminated. The worker exclusively owns the pixbuf
    // until unref, and copies only rows within the length returned by GdkPixbuf.
    unsafe {
        let p =
            gdk_pixbuf_new_from_file_at_scale(path.as_ptr(), size, size, 1, std::ptr::null_mut());
        if p.is_null() {
            return None;
        }
        let mut len = 0;
        let data = gdk_pixbuf_get_pixels_with_length(p, &mut len);
        let (w, h) = (gdk_pixbuf_get_width(p), gdk_pixbuf_get_height(p));
        let stride = gdk_pixbuf_get_rowstride(p);
        let channels = gdk_pixbuf_get_n_channels(p);
        let mut pixels = Vec::new();
        if !data.is_null()
            && stride > 0
            && matches!(channels, 3 | 4)
            && (1..=size).contains(&w)
            && (1..=size).contains(&h)
        {
            for row in std::slice::from_raw_parts(data, len as usize)
                .chunks(stride as usize)
                .take(h as usize)
            {
                for pixel in row.chunks_exact(channels as usize).take(w as usize) {
                    if let [r, g, b, rest @ ..] = pixel {
                        let a = rest.first().copied().unwrap_or(255);
                        let premul = |v: &u8| (u16::from(*v) * u16::from(a) / 255) as u8;
                        pixels.extend_from_slice(&[premul(b), premul(g), premul(r), a]);
                    }
                }
            }
        }
        g_object_unref(p);
        (!pixels.is_empty() && pixels.len() == (w * h * 4) as usize).then_some((pixels, (w, h)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kitty_asset_is_scoped_to_the_install_prefix() -> Result<(), Box<dyn std::error::Error>> {
        let root = env::temp_dir().join(format!("soopr-icon-test-{}", std::process::id()));
        let exe = root.join("bin/sooprwm");
        let branding = root.join("share/soopr/branding");
        fs::create_dir_all(&branding)?;
        let svg = branding.join("soopr-kitty.svg");
        fs::write(
            &svg,
            include_bytes!("../../../../assets/branding/soopr-kitty.svg"),
        )?;
        assert_eq!(kitty_asset(&exe).as_ref(), Some(&svg));
        let (pixels, size) = decode(&svg, 256).ok_or("SVG loader unavailable")?;
        assert_eq!(size, (256, 256));
        assert!(pixels.starts_with(&[0; 4]));
        assert!(pixels.as_chunks::<4>().0.contains(&[250, 250, 245, 255]));
        let mut light = pixels.clone();
        tint_light(&mut light);
        assert!(light.as_chunks::<4>().0.contains(&[69, 47, 38, 255]));
        assert!(
            pixels
                .iter()
                .skip(3)
                .step_by(4)
                .eq(light.iter().skip(3).step_by(4))
        );
        fs::remove_dir_all(root)?;
        assert_eq!(kitty_asset(&exe), None);
        Ok(())
    }

    #[test]
    fn light_kitty_keeps_transparency() {
        let mut pixels = [0, 0, 0, 0, 245, 250, 250, 255, 123, 125, 125, 128];
        tint_light(&mut pixels);
        assert_eq!(pixels, [0, 0, 0, 0, 69, 47, 38, 255, 34, 23, 19, 128]);
    }
}
