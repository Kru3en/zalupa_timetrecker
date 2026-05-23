use anyhow::{Context, Result};
use rayon::prelude::*;
use rayon::ThreadPoolBuilder;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    Arc,
};
use std::thread;
use std::time::Duration;
use std::time::Instant;
use walkdir::WalkDir;

const EXTENSIONS: &[&str] = &[
    "mp4", "avi", "mov", "mkv", "wmv", "flv", "webm", "m4v", "mpg", "mpeg",
];

fn is_video_file(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .map(|ext| EXTENSIONS.iter().any(|e| ext.eq_ignore_ascii_case(e)))
        .unwrap_or(false)
}

fn format_time(seconds: f64) -> String {
    let total = seconds.round() as u64;
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let secs = total % 60;

    if hours > 0 {
        format!("{} ч, {}мин {}с", hours, minutes, secs)
    } else if minutes > 0 {
        format!("{}мин {}с", minutes, secs)
    } else {
        format!("{}с", secs)
    }
}

fn format_elapsed(seconds: f64) -> String {
    if seconds >= 60.0 {
        format!("{:.2}с ({:.2} мин)", seconds, seconds / 60.0)
    } else {
        format!("{:.2}с", seconds)
    }
}

fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;

    let bytes = bytes as f64;
    if bytes >= GB {
        format!("{:.2} ГБ", bytes / GB)
    } else if bytes >= MB {
        format!("{:.2} МБ", bytes / MB)
    } else if bytes >= KB {
        format!("{:.2} КБ", bytes / KB)
    } else {
        format!("{:.0} Б", bytes)
    }
}

fn print_progress(completed: usize, total: usize, completed_bytes: u64, total_bytes: u64, elapsed: f64) {
    let percent = if total == 0 {
        100.0
    } else {
        completed as f64 * 100.0 / total as f64
    };
    let speed_mib = if elapsed > 0.0 {
        completed_bytes as f64 / 1024.0 / 1024.0 / elapsed
    } else {
        0.0
    };
    let bar_width = 30;
    let filled = if total == 0 {
        bar_width
    } else {
        completed * bar_width / total
    };
    let bar = format!("{}{}", "#".repeat(filled), "-".repeat(bar_width - filled));

    print!(
        "\x1B[2K\rПрогресс: [{}] {:>6.2}% | {:>5}/{} | {} / {} | {:>7.2} МБ/с | прошло: {:>7.2}с",
        bar,
        percent,
        completed,
        total,
        format_size(completed_bytes),
        format_size(total_bytes),
        speed_mib,
        elapsed
    );
    io::stdout().flush().ok();
}

fn ffprobe_path() -> OsString {
    if let Ok(current_exe) = env::current_exe() {
        if let Some(exe_dir) = current_exe.parent() {
            let bundled_ffprobe = exe_dir.join("ffprobe.exe");
            if bundled_ffprobe.exists() {
                return bundled_ffprobe.into_os_string();
            }
        }
    }

    let Some(local_app_data) = env::var_os("LOCALAPPDATA") else {
        return OsString::from("ffprobe");
    };

    let link_path = PathBuf::from(&local_app_data)
        .join("Microsoft")
        .join("WinGet")
        .join("Links")
        .join("ffprobe.exe");
    if link_path.exists() {
        return link_path.into_os_string();
    }

    let packages_path = PathBuf::from(local_app_data)
        .join("Microsoft")
        .join("WinGet")
        .join("Packages");
    if let Ok(entries) = fs::read_dir(packages_path) {
        for entry in entries.flatten() {
            let package_path = entry.path();
            let Some(package_name) = package_path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if !package_name.starts_with("Gyan.FFmpeg_") {
                continue;
            }

            if let Ok(version_entries) = fs::read_dir(package_path) {
                for version_entry in version_entries.flatten() {
                    let ffprobe = version_entry.path().join("bin").join("ffprobe.exe");
                    if ffprobe.exists() {
                        return ffprobe.into_os_string();
                    }
                }
            }
        }
    }

    OsString::from("ffprobe")
}

fn get_video_duration(file_path: &Path, ffprobe: &OsStr) -> Result<f64> {
    let output = Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(file_path)
        .output()
        .with_context(|| "Не удалось запустить ffprobe. Убедитесь, что FFmpeg установлен и доступен в PATH")?;

    if !output.status.success() {
        anyhow::bail!("ffprobe не смог прочитать файл: {}", file_path.display());
    }

    let duration = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<f64>()
        .with_context(|| format!("Не удалось прочитать длительность: {}", file_path.display()))?;

    Ok(duration)
}

fn scan_folder(folder_path: &Path, started_at: Instant) -> Result<(f64, usize)> {
    if !folder_path.exists() {
        anyhow::bail!("Папка не существует: {}", folder_path.display());
    }
    if !folder_path.is_dir() {
        anyhow::bail!("Указанный путь не является папкой: {}", folder_path.display());
    }

    println!("\n🔎 Ищу видеофайлы...");

    let mut video_files: Vec<PathBuf> = WalkDir::new(folder_path)
        .into_iter()
        .filter_map(|e| e.ok())
        .map(|e| e.into_path())
        .filter(|p| p.is_file() && is_video_file(p))
        .collect();

    video_files.shrink_to_fit();

    if video_files.is_empty() {
        return Ok((0.0, 0));
    }

    let file_sizes: Vec<u64> = video_files
        .iter()
        .map(|path| path.metadata().map(|metadata| metadata.len()).unwrap_or(0))
        .collect();
    let total_bytes: u64 = file_sizes.iter().sum();

    let ffprobe = ffprobe_path();
    let total_files = video_files.len();
    let completed_files = Arc::new(AtomicUsize::new(0));
    let completed_bytes = Arc::new(AtomicU64::new(0));
    let finished = Arc::new(AtomicBool::new(false));

    let progress_completed = Arc::clone(&completed_files);
    let progress_completed_bytes = Arc::clone(&completed_bytes);
    let progress_finished = Arc::clone(&finished);
    let progress_handle = thread::spawn(move || {
        while !progress_finished.load(Ordering::Relaxed) {
            let completed = progress_completed.load(Ordering::Relaxed);
            let bytes = progress_completed_bytes.load(Ordering::Relaxed);
            print_progress(completed, total_files, bytes, total_bytes, started_at.elapsed().as_secs_f64());
            thread::sleep(Duration::from_millis(200));
        }

        let completed = progress_completed.load(Ordering::Relaxed);
        let bytes = progress_completed_bytes.load(Ordering::Relaxed);
        print_progress(completed, total_files, bytes, total_bytes, started_at.elapsed().as_secs_f64());
        println!();
    });

    let total_duration: f64 = video_files
        .par_iter()
        .enumerate()
        .filter_map(|(index, path)| {
            let duration = get_video_duration(path, ffprobe.as_os_str()).ok();
            completed_bytes.fetch_add(file_sizes[index], Ordering::Relaxed);
            completed_files.fetch_add(1, Ordering::Relaxed);
            duration
        })
        .sum();

    finished.store(true, Ordering::Relaxed);
    progress_handle.join().ok();

    Ok((total_duration.max(0.0), total_files))
}

fn main() -> Result<()> {
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);

    ThreadPoolBuilder::new()
        .num_threads(threads)
        .build_global()
        .ok();

    println!("{}", "=".repeat(60));
    println!("📊 ПОДСЧЁТ ДЛИТЕЛЬНОСТИ ВИДЕО В ПАПКЕ");
    println!("{}", "=".repeat(60));
    println!("Для выхода введите: exit, quit, q или выход");

    loop {
        let mut input = String::new();
        print!("\n📁 Введите путь к папке: ");
        io::stdout().flush().ok();
        io::stdin().read_line(&mut input)?;

        let input = input.trim().trim_matches('"').trim_matches('\'');
        if matches!(input.to_lowercase().as_str(), "exit" | "quit" | "q" | "выход") {
            println!("\nГотово, выходим.");
            break;
        }

        let folder_path = if input.is_empty() {
            let current_dir = env::current_dir()?.display().to_string();
            println!("   Используется текущая папка: {}", current_dir);
            current_dir
        } else {
            input.to_string()
        };

        let folder = PathBuf::from(folder_path);
        let started_at = Instant::now();
        let scan_result = scan_folder(&folder, started_at);
        let elapsed = started_at.elapsed().as_secs_f64();

        let (total_duration, total_files) = match scan_result {
            Ok(result) => result,
            Err(error) => {
                println!("\n❌ Ошибка: {error}");
                println!("⏱️  Подсчёт занял: {}", format_elapsed(elapsed));
                continue;
            }
        };

        if total_files == 0 {
            println!("\n❌ Видеофайлы не найдены!");
            println!("⏱️  Подсчёт занял: {}", format_elapsed(elapsed));
            continue;
        }

        println!("\n{}", "=".repeat(60));
        println!("📊 ИТОГОВАЯ СТАТИСТИКА");
        println!("{}", "=".repeat(60));
        println!("📁 Папка: {}", folder.display());
        println!("🎬 Всего видеофайлов: {}", total_files);
        println!("⏱️  Общая длительность: {}", format_time(total_duration));
        println!("   ({:.0} минут / {:.2} часов)", total_duration / 60.0, total_duration / 3600.0);
        println!("⏱️  Подсчёт занял: {}", format_elapsed(elapsed));
        println!("{}", "=".repeat(60));
    }

    Ok(())
}