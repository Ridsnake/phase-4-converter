#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde::Serialize;
use serde_json::Value;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tauri::{Emitter, Window};

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x08000000;

#[derive(Serialize)]
struct VideoInfo {
    file_name: String,
    duration_secs: f64,
    resolution: String,
    codec: String,
    size_mb: f64,
}

#[derive(Serialize)]
struct ConversionResult {
    output_path: String,
    output_name: String,
    output_size_mb: f64,
}

#[derive(Serialize, Clone)]
struct EncoderSupport {
    available: bool,
    h264_encoder: Option<String>,
    hevc_encoder: Option<String>,
    label: String,
}

fn hidden_command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(target_os = "windows")]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

#[tauri::command]
fn detect_hw_encoders() -> EncoderSupport {
    let output = hidden_command("ffmpeg")
        .args(["-hide_banner", "-encoders"])
        .output();

    if let Ok(out) = output {
        let list = String::from_utf8_lossy(&out.stdout);

        if list.contains("h264_amf") || list.contains("hevc_amf") {
            return EncoderSupport {
                available: true,
                h264_encoder: list.contains("h264_amf").then(|| "h264_amf".into()),
                hevc_encoder: list.contains("hevc_amf").then(|| "hevc_amf".into()),
                label: "AMD AMF".into(),
            };
        }
        if list.contains("h264_nvenc") || list.contains("hevc_nvenc") {
            return EncoderSupport {
                available: true,
                h264_encoder: list.contains("h264_nvenc").then(|| "h264_nvenc".into()),
                hevc_encoder: list.contains("hevc_nvenc").then(|| "hevc_nvenc".into()),
                label: "NVIDIA NVENC".into(),
            };
        }
        if list.contains("h264_qsv") || list.contains("hevc_qsv") {
            return EncoderSupport {
                available: true,
                h264_encoder: list.contains("h264_qsv").then(|| "h264_qsv".into()),
                hevc_encoder: list.contains("hevc_qsv").then(|| "hevc_qsv".into()),
                label: "Intel QSV".into(),
            };
        }
    }

    EncoderSupport {
        available: false,
        h264_encoder: None,
        hevc_encoder: None,
        label: "CPU".into(),
    }
}

#[tauri::command]
fn probe_video(path: String) -> Result<VideoInfo, String> {
    let input_path = Path::new(&path);
    let file_name = input_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("UNBEKANNT")
        .to_string();

    let output = hidden_command("ffprobe")
        .args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
            &path,
        ])
        .output()
        .map_err(|e| format!("FFPROBE_ERR: {}", e))?;

    if !output.status.success() {
        return Err("Videodatei konnte nicht gelesen werden.".into());
    }

    let json: Value = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("JSON_ERR: {}", e))?;

    let duration_secs = json["format"]["duration"]
        .as_str()
        .and_then(|d| d.parse::<f64>().ok())
        .unwrap_or(0.0);

    let size_bytes = json["format"]["size"]
        .as_str()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let size_mb = (size_bytes as f64) / (1024.0 * 1024.0);

    let mut resolution = String::from("UNBEKANNT");
    let mut codec = String::from("UNBEKANNT");

    if let Some(streams) = json["streams"].as_array() {
        if let Some(video_stream) = streams.iter().find(|s| s["codec_type"] == "video") {
            let w = video_stream["width"].as_u64().unwrap_or(0);
            let h = video_stream["height"].as_u64().unwrap_or(0);
            if w > 0 && h > 0 {
                resolution = format!("{}x{}", w, h);
            }
            if let Some(c) = video_stream["codec_name"].as_str() {
                codec = c.to_uppercase();
            }
        }
    }

    Ok(VideoInfo {
        file_name,
        duration_secs,
        resolution,
        codec,
        size_mb,
    })
}

fn build_unique_output_path(input_path: &str, ext: &str) -> Result<PathBuf, String> {
    let downloads_dir = dirs::download_dir()
        .ok_or_else(|| "System-Downloads-Ordner nicht gefunden.".to_string())?;

    let stem = Path::new(input_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("video");

    let first_candidate = downloads_dir.join(format!("{}_converted.{}", stem, ext));
    if !first_candidate.exists() {
        return Ok(first_candidate);
    }

    let mut counter = 2;
    loop {
        let next = downloads_dir.join(format!("{}_converted_{}.{}", stem, counter, ext));
        if !next.exists() {
            return Ok(next);
        }
        counter += 1;
    }
}

fn append_hw_args(args: &mut Vec<String>, encoder: &str, qp: &str) {
    args.extend(["-c:v".into(), encoder.into()]);

    if encoder.ends_with("_amf") {
        args.extend([
            "-quality".into(),
            "quality".into(),
            "-rc".into(),
            "cqp".into(),
            "-qp_i".into(),
            qp.into(),
            "-qp_p".into(),
            qp.into(),
        ]);
    } else if encoder.ends_with("_nvenc") {
        args.extend([
            "-preset".into(),
            "p5".into(),
            "-rc".into(),
            "vbr".into(),
            "-cq".into(),
            qp.into(),
            "-b:v".into(),
            "0".into(),
        ]);
    } else if encoder.ends_with("_qsv") {
        args.extend([
            "-preset".into(),
            "medium".into(),
            "-global_quality".into(),
            qp.into(),
        ]);
    }
}

#[tauri::command]
async fn convert_video(
    window: Window,
    input_path: String,
    format: String,
    quality: String,
    duration_secs: f64,
    use_gpu: bool,
) -> Result<ConversionResult, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let ext = match format.as_str() {
            "mp4_h264" | "mp4_h265" => "mp4",
            "mkv_h265" => "mkv",
            "webm_vp9" => "webm",
            _ => return Err("Unbekanntes Zielformat.".into()),
        };

        let hw = detect_hw_encoders();
        let out_path = build_unique_output_path(&input_path, ext)?;
        let out_str = out_path.to_string_lossy().to_string();

        let mut args: Vec<String> = vec![
            "-y".into(),
            "-i".into(),
            input_path.clone(),
            "-progress".into(),
            "pipe:1".into(),
            "-nostats".into(),
        ];

        if quality == "copy" {
            args.extend(["-c".into(), "copy".into()]);
        } else {
            // Angepasste Werte für H.264 vs. H.265, damit H.265 nicht unnötig aufgebläht wird
            let (q_h264, q_h265, q_vp9, cpu_preset) = match quality.as_str() {
                "high" => ("18", "20", "24", "medium"),
                "compact" => ("27", "28", "36", "veryfast"),
                _ => ("22", "24", "31", "fast"), // balanced
            };

            match format.as_str() {
                "mp4_h264" => {
                    if use_gpu {
                        if let Some(enc) = &hw.h264_encoder {
                            append_hw_args(&mut args, enc, q_h264);
                        } else {
                            args.extend([
                                "-c:v".into(), "libx264".into(),
                                "-crf".into(), q_h264.into(),
                                "-preset".into(), cpu_preset.into(),
                            ]);
                        }
                    } else {
                        args.extend([
                            "-c:v".into(), "libx264".into(),
                            "-crf".into(), q_h264.into(),
                            "-preset".into(), cpu_preset.into(),
                        ]);
                    }
                    args.extend([
                        "-pix_fmt".into(), "yuv420p".into(),
                        "-c:a".into(), "aac".into(),
                        "-b:a".into(), "192k".into(),
                        "-movflags".into(), "+faststart".into(),
                    ]);
                }
                "mp4_h265" => {
                    if use_gpu {
                        if let Some(enc) = &hw.hevc_encoder {
                            append_hw_args(&mut args, enc, q_h265);
                        } else {
                            args.extend([
                                "-c:v".into(), "libx265".into(),
                                "-crf".into(), q_h265.into(),
                                "-preset".into(), cpu_preset.into(),
                            ]);
                        }
                    } else {
                        args.extend([
                            "-c:v".into(), "libx265".into(),
                            "-crf".into(), q_h265.into(),
                            "-preset".into(), cpu_preset.into(),
                        ]);
                    }
                    args.extend([
                        "-pix_fmt".into(), "yuv420p".into(),
                        "-tag:v".into(), "hvc1".into(),
                        "-c:a".into(), "aac".into(),
                        "-b:a".into(), "192k".into(),
                        "-movflags".into(), "+faststart".into(),
                    ]);
                }
                "mkv_h265" => {
                    if use_gpu {
                        if let Some(enc) = &hw.hevc_encoder {
                            append_hw_args(&mut args, enc, q_h265);
                        } else {
                            args.extend([
                                "-c:v".into(), "libx265".into(),
                                "-crf".into(), q_h265.into(),
                                "-preset".into(), cpu_preset.into(),
                            ]);
                        }
                    } else {
                        args.extend([
                            "-c:v".into(), "libx265".into(),
                            "-crf".into(), q_h265.into(),
                            "-preset".into(), cpu_preset.into(),
                        ]);
                    }
                    args.extend(["-c:a".into(), "copy".into()]);
                }
                "webm_vp9" => {
                    args.extend([
                        "-c:v".into(), "libvpx-vp9".into(),
                        "-crf".into(), q_vp9.into(),
                        "-b:v".into(), "0".into(),
                        "-deadline".into(), "good".into(),
                        "-cpu-used".into(), "2".into(),
                        "-row-mt".into(), "1".into(),
                        "-c:a".into(), "libopus".into(),
                        "-b:a".into(), "160k".into(),
                    ]);
                }
                _ => {}
            }
        }

        args.push(out_str.clone());

        let mut child = hidden_command("ffmpeg")
            .args(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("FFMPEG_START_ERR: {}", e))?;

        if let Some(stdout) = child.stdout.take() {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                if let Some(us_str) = line.strip_prefix("out_time_us=") {
                    if let Ok(us) = us_str.trim().parse::<f64>() {
                        if duration_secs > 0.0 {
                            let current_secs = us / 1_000_000.0;
                            let pct = ((current_secs / duration_secs) * 100.0).clamp(0.0, 99.0);
                            let _ = window.emit("conversion-progress", pct.round() as u32);
                        }
                    }
                }
            }
        }

        let output = child
            .wait_with_output()
            .map_err(|e| format!("FFMPEG_WAIT_ERR: {}", e))?;

        if !output.status.success() {
            let err_text = String::from_utf8_lossy(&output.stderr);
            let last_lines: Vec<&str> = err_text.lines().rev().take(4).collect();
            return Err(format!(
                "FFMPEG_ERR: {}",
                last_lines.into_iter().rev().collect::<Vec<_>>().join(" | ")
            ));
        }

        let _ = window.emit("conversion-progress", 100u32);

        let meta = std::fs::metadata(&out_path)
            .map_err(|e| format!("OUTPUT_MISSING: {}", e))?;
        let output_size_mb = (meta.len() as f64) / (1024.0 * 1024.0);
        let output_name = out_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("output")
            .to_string();

        Ok(ConversionResult {
            output_path: out_str,
            output_name,
            output_size_mb,
        })
    })
    .await
    .map_err(|e| format!("TASK_ERR: {}", e))?
}

#[tauri::command]
fn reveal_in_explorer(path: String) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        let normalized = path.replace('/', "\\");
        let clean_path = normalized.strip_prefix(r"\\?\").unwrap_or(&normalized);
        Command::new("explorer.exe")
            .raw_arg(format!("/select,\"{}\"", clean_path))
            .spawn()
            .map_err(|e| format!("EXPLORER_ERR: {}", e))?;
    }
    Ok(())
}

#[tauri::command]
fn open_url(url: String) -> Result<(), String> {
    if !url.starts_with("https://") {
        return Err("Nur HTTPS-Links sind erlaubt.".into());
    }
    #[cfg(target_os = "windows")]
    {
        Command::new("rundll32.exe")
            .args(["url.dll,FileProtocolHandler", &url])
            .spawn()
            .map_err(|e| format!("BROWSER_ERR: {}", e))?;
    }
    Ok(())
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![
            detect_hw_encoders,
            probe_video,
            convert_video,
            reveal_in_explorer,
            open_url
        ])
        .run(tauri::generate_context!())
        .expect("Fehler beim Starten der Anwendung");
}