//! Opt-in publication by one local desktop account. The greeter reads only
//! the fixed bundle and never follows a path supplied by the desktop.
use crate::{EnginePaths, media, read_state};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::Path,
};

const CACHE: &str = "/var/lib/soopr-signin";
const OWNER: &str = "/etc/soopr/signin-owner";
const MAX_MOTION: u64 = 128 << 20;

fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

fn clear_pending(dir: &Path) -> io::Result<()> {
    remove(&dir.join(".pending"))?;
    for extension in [
        "jpg", "jpeg", "png", "apng", "webp", "bmp", "tif", "tiff", "gif", "avif", "mp4", "mkv",
        "mov", "webm",
    ] {
        remove(&dir.join(format!(".source.{extension}")))?;
    }
    Ok(())
}

// Avoid copying or reopening the decoder on login, theme-only edits and
// repeated configuration events. Only compare files owned by the publisher.
fn fresh(path: &Path, stamp: &str) -> bool {
    let Ok(file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    else {
        return false;
    };
    if !file.metadata().is_ok_and(|m| {
        m.is_file()
            && m.uid() == rustix::process::getuid().as_raw()
            && m.nlink() == 1
            && m.mode() & 0o7777 == 0o640
    }) {
        return false;
    }
    let mut line = String::new();
    BufReader::new(file.take(160)).read_line(&mut line).is_ok()
        && line.split_whitespace().nth(6) == Some(stamp)
}

fn publish(dir: &Path, path: &Path, speed: f64, scale: f64) -> io::Result<()> {
    let ext = path
        .extension()
        .and_then(|v| v.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !path.is_absolute() || !soopr_theme::is_supported_wallpaper_file(path) {
        return Err(io::Error::other("Unsupported wallpaper"));
    }
    let mut source = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = source.metadata()?;
    if !meta.is_file() || meta.len() == 0 {
        return Err(io::Error::other("Missing wallpaper"));
    }
    let stamp = blake3::hash(
        format!(
            "{} {} {} {} {} {ext} {speed} {scale}",
            meta.dev(),
            meta.ino(),
            meta.len(),
            meta.ctime(),
            meta.ctime_nsec()
        )
        .as_bytes(),
    )
    .to_hex();
    if fresh(&dir.join("current"), stamp.as_str()) {
        return Ok(());
    }
    // Validate the exact snapshot we publish. Larger videos share only a
    // decoded poster. No home path or user-supplied markup enters the bundle.
    let snapshot = dir.join(format!(".source.{ext}"));
    let pending = dir.join(".pending");
    let create = |path: &Path| {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
    };
    let result = (|| {
        let small = meta.len() <= MAX_MOTION;
        if small {
            let mut copy = create(&snapshot)?;
            if io::copy(
                &mut Read::by_ref(&mut source).take(MAX_MOTION + 1),
                &mut copy,
            )? != meta.len()
            {
                return Err(io::Error::other("Wallpaper changed"));
            }
        }
        let (mut image, motion) =
            media::decode(if small { &snapshot } else { path }).map_err(io::Error::other)?;
        if image.width() > 3840 || image.height() > 2160 {
            image = image.thumbnail(3840, 2160);
        }
        let frame = image.into_rgba8();
        let kind = if small && motion.is_some() {
            ext.as_str()
        } else {
            "still"
        };
        let mut file = create(&pending)?;
        writeln!(
            file,
            "SOOPR1 {} {} {speed} {scale} {kind} {stamp}",
            frame.width(),
            frame.height()
        )?;
        file.write_all(frame.as_raw())?;
        if kind != "still" {
            let mut data = File::open(&snapshot)?.take(MAX_MOTION);
            io::copy(&mut data, &mut file)?;
        }
        file.set_permissions(fs::Permissions::from_mode(0o640))?;
        file.sync_all()?;
        fs::rename(&pending, dir.join("current"))
    })();
    remove(&snapshot)?;
    remove(&pending)?;
    result
}

pub fn sync(paths: &EnginePaths, explicit: bool) -> io::Result<()> {
    let uid = rustix::process::getuid().as_raw();
    let dir = Path::new(CACHE);
    if rustix::process::geteuid().as_raw() != uid
        || uid < 1000
        || fs::read_to_string(OWNER)
            .ok()
            .and_then(|s| s.trim().parse().ok())
            != Some(uid)
    {
        return if explicit {
            Err(io::Error::other(
                "Sign-in sharing is unavailable for this account",
            ))
        } else {
            Ok(())
        };
    }
    let meta = dir.symlink_metadata()?;
    if !meta.is_dir() || meta.uid() != 0 || meta.mode() & 0o2007 != 0o2000 {
        return Err(io::Error::other("Unsafe sign-in cache"));
    }
    let guard = File::open(dir)?;
    rustix::fs::flock(&guard, rustix::fs::FlockOperation::LockExclusive)?;
    let current = dir.join("current");
    // Read after taking the lock so stale daemon jobs cannot undo opt-out.
    let config = soopr_config::load_and_validate_config(&soopr_config::default_config_path())
        .map_err(io::Error::other)?
        .config;
    if !config.theme.signin_wallpaper {
        remove(&current)?;
        return clear_pending(dir);
    }
    clear_pending(dir)?;
    let result = read_state(&paths.state_file_path())
        .and_then(|s| s.wallpaper)
        .ok_or_else(|| io::Error::other("No active wallpaper"))
        .and_then(|path| {
            publish(
                dir,
                &path,
                config.theme.wallpaper_speed,
                if config.animations.enabled {
                    config.animations.duration_scale
                } else {
                    0.
                },
            )
        });
    if result.is_err() {
        remove(&current)?;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn snapshot_is_bounded_atomic_and_does_not_follow_links()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("soopr-share-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let image = dir.join("private.png");
        image::RgbImage::new(10, 20).save(&image)?;
        let link = dir.join("link.png");
        symlink(&image, &link)?;
        assert!(publish(&dir, &link, 1., 1.).is_err());
        let current = dir.join("current");
        symlink(&image, &current)?;
        publish(&dir, &image, 2., 0.5)?;
        let meta = current.symlink_metadata()?;
        assert!(meta.is_file());
        assert_eq!(meta.mode() & 0o777, 0o640);
        let data = fs::read(&current)?;
        assert!(data.starts_with(b"SOOPR1 10 20 2 0.5 still "));
        assert!(!data.windows(7).any(|s| s == b"private"));
        assert_eq!(image::image_dimensions(&image)?, (10, 20));
        publish(&dir, &image, 2., 0.5)?;
        assert_eq!(meta.ino(), current.metadata()?.ino());
        publish(&dir, &image, 4., 1.)?;
        assert_ne!(meta.ino(), current.metadata()?.ino());
        fs::write(&image, b"not media")?;
        assert!(publish(&dir, &image, 1., 1.).is_err());
        assert!(!dir.join(".pending").exists());
        assert!(!dir.join(".source.png").exists());
        remove(&current)?;
        remove(&current)?;
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
