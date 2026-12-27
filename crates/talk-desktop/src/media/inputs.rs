#[cfg(not(target_os = "android"))]
use gst::prelude::*;
#[cfg(target_os = "linux")]
use std::process::Stdio;
#[cfg(target_os = "linux")]
use tokio::process::Command;

pub struct Input {
    pub label: String,
    pub device: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Processing {
    pub noise: i32,
    pub echo: bool,
    pub gain: bool,
}
impl Default for Processing {
    fn default() -> Self {
        Self {
            noise: 2,
            echo: true,
            gain: true,
        }
    }
}
#[derive(Default, Clone)]
pub struct Selection {
    pub speaker_request: u64,
    pub processing: Processing,
    pub camera: String,
    pub mic: String,
    pub speaker: String,
}

#[derive(Default)]
pub struct Inputs {
    pub cameras: Vec<Input>,
    pub mics: Vec<Input>,
    pub speakers: Vec<Input>,
}

impl Inputs {
    #[cfg(windows)]
    pub async fn discover(camera: bool, mic: bool) -> Self {
        tokio::task::spawn_blocking(move || windows_devices(camera, mic))
            .await
            .unwrap_or_default()
    }

    #[cfg(target_os = "android")]
    pub async fn discover(camera: bool, mic: bool) -> Self {
        let (video, audio) = crate::android::request_capture(camera, mic).await;
        let (cameras, speakers) = tokio::task::spawn_blocking(move || {
            let cameras = if video {
                crate::android::cameras()
            } else {
                Vec::new()
            };
            (cameras, crate::android::audio::outputs())
        })
        .await
        .unwrap_or_default();
        Self {
            cameras,
            mics: if audio {
                vec![Input {
                    label: "System microphone".into(),
                    device: String::new(),
                }]
            } else {
                Vec::new()
            },
            speakers,
        }
    }

    #[cfg(target_os = "linux")]
    pub async fn discover(camera: bool, mic: bool) -> Self {
        let cameras = camera.then(|| tokio::task::spawn_blocking(cameras));
        let mut mics = vec![Input {
            label: "System microphone".into(),
            device: "default".into(),
        }];
        let mut speakers = vec![Input {
            label: "System output".into(),
            device: String::new(),
        }];
        let mut command = Command::new("/usr/bin/pw-dump");
        command
            .arg("-N")
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        if let Ok(Ok(output)) =
            tokio::time::timeout(std::time::Duration::from_secs(2), command.output()).await
            && output.status.success()
            && let Ok(nodes) = serde_json::from_slice::<Vec<serde_json::Value>>(&output.stdout)
        {
            if mic {
                mics.extend(routes(&nodes, "Audio/Source"));
            }
            speakers.extend(routes(&nodes, "Audio/Sink"));
        }
        let cameras = match cameras {
            Some(task) => task.await.unwrap_or_default(),
            None => Vec::new(),
        };
        Self {
            cameras,
            mics,
            speakers,
        }
    }
}

#[cfg(windows)]
fn windows_devices(camera: bool, mic: bool) -> Inputs {
    let default = |label: &str| Input {
        label: label.to_owned(),
        device: String::new(),
    };
    let mut list = Inputs {
        speakers: vec![default("System output")],
        ..Inputs::default()
    };
    if super::SYNTHETIC {
        if camera {
            list.cameras.push(default("System camera"));
        }
        if mic {
            list.mics.push(default("System microphone"));
        }
        return list;
    }
    if gst::init().is_err() {
        return list;
    }
    let monitor = gst::DeviceMonitor::new();
    if camera {
        monitor.add_filter(Some("Video/Source"), None);
    }
    if mic {
        monitor.add_filter(Some("Audio/Source"), None);
    }
    monitor.add_filter(Some("Audio/Sink"), None);
    if monitor.start().is_err() {
        return list;
    }
    for device in monitor.devices() {
        let Ok(element) = device.create_element(None) else {
            continue;
        };
        let Some(factory) = element.factory() else {
            continue;
        };
        let (entries, key, label) = match factory.name().as_str() {
            "mfvideosrc" if camera => (&mut list.cameras, "device-path", "System camera"),
            // WASAPI also exposes each render endpoint as a loopback
            // source. Those are computer audio, never microphone choices.
            "wasapi2src" if mic && !element.property::<bool>("loopback") => {
                (&mut list.mics, "device", "System microphone")
            }
            "wasapi2sink" => (&mut list.speakers, "device", "System output"),
            _ => continue,
        };
        // A default source is only usable if the provider found an input.
        // Advertising absent devices also adds tracks to the join request.
        if entries.is_empty() {
            entries.push(default(label));
        }
        let Some(id) = element
            .property::<Option<String>>(key)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if !entries.iter().any(|entry| entry.device == id) {
            entries.push(Input {
                label: device.display_name().to_string(),
                device: id,
            });
        }
    }
    monitor.stop();
    list
}

#[cfg(target_os = "linux")]
fn cameras() -> Vec<Input> {
    let mut list = Vec::new();
    if gst::init().is_ok()
        && let Some(provider) = gst::DeviceProviderFactory::by_name("v4l2deviceprovider")
    {
        for device in provider.devices() {
            if device.has_classes("Video/Source")
                && device.caps().is_some_and(|caps| {
                    caps.iter()
                        .any(|s| matches!(s.name().as_str(), "video/x-raw" | "image/jpeg"))
                })
                && let Some(props) = device.properties()
                && let Ok(path) = props.get::<String>("device.path")
            {
                let name = device.display_name();
                let node = path.trim_start_matches("/dev/video");
                list.push(Input {
                    label: format!("{node} · {name}"),
                    device: path,
                });
            }
        }
    }
    list.sort_by(|a, b| a.device.cmp(&b.device));
    if list.is_empty() {
        list.push(Input {
            label: "Default camera".into(),
            device: "/dev/video0".into(),
        });
    }
    list
}

#[cfg(target_os = "linux")]
fn routes(nodes: &[serde_json::Value], class: &str) -> Vec<Input> {
    let mut names = std::collections::HashMap::new();
    nodes
        .iter()
        .filter_map(|node| {
            let props = &node["info"]["props"];
            if node["type"] != "PipeWire:Interface:Node" || props["media.class"] != class {
                return None;
            }
            let name = props["node.name"].as_str()?;
            // This is an ALSA PCM argument, never a GStreamer pipeline fragment.
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_.:-".contains(&c))
            {
                return None;
            }
            let label = props["node.description"].as_str().unwrap_or(name);
            let count = names.entry(label).or_insert(0);
            *count += 1;
            Some(Input {
                label: if *count > 1 {
                    format!("{count} · {label}")
                } else {
                    label.to_owned()
                },
                device: format!("pipewire:NODE={name}"),
            })
        })
        .collect()
}

#[cfg(target_os = "linux")]
#[test]
fn audio_routes_separate_sources_from_outputs() {
    let nodes: Vec<serde_json::Value> = serde_json::from_slice(br#"[
        {"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Audio/Source","node.name":"alsa_input.usb-1","node.description":"Studio, Mic"}}},
        {"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Audio/Source","node.name":"alsa_input.usb-2","node.description":"Studio, Mic"}}},
        {"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Audio/Sink","node.name":"speaker"}}},
        {"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Audio/Source","node.name":"bad,SERVER=other"}}}
    ]"#).unwrap();
    assert_eq!(
        routes(&nodes, "Audio/Sink")[0].device,
        "pipewire:NODE=speaker"
    );
    let list = routes(&nodes, "Audio/Source");
    assert_eq!(list.len(), 2);
    assert_ne!(list[0].label, list[1].label);
    assert_eq!(list[1].device, "pipewire:NODE=alsa_input.usb-2");
    assert_eq!(list[0].label, "Studio, Mic");
    assert_eq!(list[0].device, "pipewire:NODE=alsa_input.usb-1");
}
