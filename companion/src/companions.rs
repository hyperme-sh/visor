//! Native controls for the independent Linux desktop mode.
use crate::mcp_dialog::{args, choose, dialog};
use serde_json::{json, Value};

fn scoped(entry: &Value, action: &str) -> Result<Value, String> {
    let mut value = json!({"action":action});
    for key in ["companion", "session", "generation"] {
        value[key] = crate::destinations::canonical_session(
            entry[key].as_str().ok_or("Missing companion scope")?,
        )
        .ok_or("Invalid companion scope")?
        .into();
    }
    Ok(value)
}
fn owner_request(mut body: Value) -> Result<Value, String> {
    let tokens = hypermesh_session::refresh_session(
        &hypermesh_session::KeyringStore,
        &hypermesh_session::Endpoints::panopticon(),
    )
    .map_err(|_| "Sign in again before managing an enrolled companion")?;
    body["owner_token"] = tokens.access_token.into();
    crate::visor::manager_request(body)
}
fn send(entry: &Value, mut body: Value) -> Result<Value, String> {
    if entry["enrolled"] == true {
        if body["action"] == "stop" || body["action"] == "load_set" {
            // Local cleanup remains available after logout or service failure.
            if let Ok(tokens) = hypermesh_session::refresh_session(
                &hypermesh_session::KeyringStore,
                &hypermesh_session::Endpoints::panopticon(),
            ) {
                body["owner_token"] = tokens.access_token.into();
            }
            crate::visor::manager_request(body)
        } else {
            owner_request(body)
        }
    } else {
        crate::visor::manager_request(body)
    }
}
pub fn run(confirmation: crate::visor::Confirmation, session: Option<&str>) -> Result<(), String> {
    loop {
        let snapshot = crate::visor::manager_request(json!({"action":"list"}))?;
        let companions = snapshot["companions"]
            .as_array()
            .ok_or("Companion list unavailable")?;
        let retained = snapshot["retained"]
            .as_array()
            .ok_or("Retained homes unavailable")?;
        if retained.len() > 128 {
            return Err("Invalid retained home count".into());
        }
        if companions.len() > 4 {
            return Err("Invalid companion count".into());
        }
        let mut rows = vec!["+ Add a private Linux desktop (2 GiB, 1 CPU)".into()];
        rows.extend(companions.iter().map(|c| {
            format!(
                "{} — {} — {}",
                if c["native"] == true {
                    "Native desktop"
                } else {
                    "Linux container desktop"
                },
                c["companion"].as_str().unwrap_or("unknown"),
                if c["native"] == true {
                    "state shown in native controls"
                } else {
                    c["phase"].as_str().unwrap_or("unknown")
                }
            )
        }));
        rows.extend(retained.iter().map(|c| {
            format!(
                "Retained home — {}",
                c["companion"].as_str().unwrap_or("unknown")
            )
        }));
        let save_index = rows.len();
        rows.push("Save current companion set".into());
        rows.push("Load or delete a saved companion set".into());
        let Some(index) = choose(&mut dialog, "Companions", "One native desktop; up to three private Linux desktops. Physical host input pauses all managed desktops. Containers have no network or shared host files.", &rows)? else { return Ok(()); };
        if index == 0 {
            if dialog(&args("question", "Add companion", "Create a paused Linux desktop with its own home and session? The installed TEST image is required."), None)?.is_some() {
                crate::visor::manager_request(json!({"action":"add"}))?;
            }
            continue;
        }
        if index == save_index {
            let Some(name) = dialog(
                &args(
                    "entry",
                    "Save companion set",
                    "Name this set of Linux companion configurations:",
                ),
                None,
            )?
            else {
                continue;
            };
            crate::visor::manager_request(json!({"action":"save_set","name":name}))?;
            continue;
        }
        if index == save_index + 1 {
            let response = crate::visor::manager_request(json!({"action":"sets"}))?;
            let sets = response["sets"]
                .as_array()
                .ok_or("Saved sets unavailable")?;
            if sets.is_empty() {
                dialog(
                    &args("info", "Saved companion sets", "No saved sets yet."),
                    None,
                )?;
                continue;
            }
            let rows = sets
                .iter()
                .map(|s| s["name"].as_str().unwrap_or("Unnamed set").to_owned())
                .collect::<Vec<_>>();
            let Some(choice) = choose(
                &mut dialog,
                "Saved companion sets",
                "Choose a saved set.",
                &rows,
            )?
            else {
                continue;
            };
            let selected = &sets[choice];
            let forum_id = selected["forum_id"].as_str();
            let mut operations = vec![
                "Load paused companions".into(),
                "Delete saved definition".into(),
            ];
            if forum_id.is_some() {
                operations.push("Open saved Squad".into());
            }
            let Some(operation) = choose(
                &mut dialog,
                "Saved companion set",
                "Loading creates fresh paused desktops and rechecks current grants.",
                &operations,
            )?
            else {
                continue;
            };
            if operation == 2 {
                let forum_id = forum_id.ok_or("No Squad forum is saved for this set.")?;
                let session = session.ok_or("Open a Visor session to recover its Squad forum.")?;
                let id = selected["id"].as_str().ok_or("Invalid saved set")?;
                let destination = crate::visor::squad_nest_request(session, Some(id))
                    .map_err(|error| format!("{error} Saved forum ID: {forum_id}"))?
                    .ok_or_else(|| format!("Configure this Visor session for saved Squad {forum_id}."))?;
                crate::window::open_url(&destination)
                    .map_err(|_| "Could not open the saved Squad forum.")?;
                continue;
            }
            if operation == 1 {
                crate::visor::manager_request(json!({"action":"delete_set","id":selected["id"]}))?;
            } else {
                let result = send(
                    &json!({"enrolled":selected["requires_owner"]}),
                    json!({"action":"load_set","id":selected["id"]}),
                )?;
                let members = result["members"].as_array().ok_or("Invalid load results")?;
                let summary = members
                    .iter()
                    .enumerate()
                    .map(|(i, m)| {
                        format!(
                            "Member {}: {} {}",
                            i + 1,
                            m["status"].as_str().unwrap_or("unknown"),
                            m["reason"].as_str().unwrap_or("")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                dialog(&args("info", "Companion set results", &summary), None)?;
            }
            continue;
        }
        if index > companions.len() {
            let entry = &retained[index - companions.len() - 1];
            let Some(action) = choose(&mut dialog, "Stopped companion", "The saved home stays isolated. Restoring configuration creates an empty, paused desktop with a fresh identity; it does not recover files or credentials.", &["Restore configuration to a new desktop".into(), "Delete retained home".into()])? else { continue; };
            let (title, message, operation) = if action == 0 {
                ("Restore companion configuration", "Create a fresh paused desktop using the saved resource limits? No files or secrets are copied. Enrolled bots require a fresh owner-authorized assignment.", "restore")
            } else {
                (
                    "Delete retained home",
                    "Permanently delete this stopped companion's private home?",
                    "delete_home",
                )
            };
            if dialog(&args("question", title, message), None)?.is_some() {
                send(entry, scoped(entry, operation)?)?;
            }
            continue;
        }
        let entry = &companions[index - 1];
        if entry["native"] == true {
            dialog(&args("info", "Native desktop", "Use Choose session and the existing native pause/resume controls for this desktop."), None)?;
            continue;
        }
        let Some(action) = choose(
            &mut dialog,
            "Linux companion",
            "Choose an operation for this exact desktop and session.",
            &[
                "View desktop snapshot".into(),
                "Resume".into(),
                "Stop and retain private home".into(),
                "Stop and delete private home".into(),
                "Clone configuration to a new desktop".into(),
                "Enroll this desktop for assigned bot tasks".into(),
                "Edit saved instructions".into(),
            ],
        )?
        else {
            continue;
        };
        if action == 0 {
            let frame = crate::visor::manager_request(scoped(entry, "view")?)?;
            snapshot_window(
                &frame,
                entry["companion"].as_str().ok_or("Invalid companion")?,
            )?;
        } else if action == 1 {
            if dialog(&args("question", "Resume companion", &format!("Allow desktop input for companion {} and session {}? Host input will pause it again.", entry["companion"], entry["session"])), None)?.is_none() { continue; }
            // Request a fresh pause-bound offer after the dialog's own physical
            // click. Any later host activity still invalidates it server-side.
            confirmation.wait()?;
            let offer = crate::visor::manager_request(scoped(entry, "offer")?)?;
            send(entry, json!({"action":"resume","offer":offer["offer"]}))?;
        } else if action == 4 {
            if dialog(&args("question", "Clone companion configuration", "Create an empty, paused desktop with the same resource limits and a fresh identity? No files or credentials are copied. Enrolled bots require a fresh owner-authorized assignment."), None)?.is_some() {
                send(entry, scoped(entry, "clone")?)?;
            }
        } else if action == 6 {
            let profile = crate::visor::manager_request(scoped(entry, "profile")?)?;
            let mut options=args("text-info","Companion instructions","Instruction text is stored locally with the configuration. Credentials stay in the host broker. Editing pauses this companion.");
            options.push("--editable".into());
            let Some(instructions) = dialog(
                &options,
                Some(
                    profile["instructions"]
                        .as_str()
                        .ok_or("Invalid instructions")?,
                ),
            )?
            else {
                continue;
            };
            let mut body = scoped(entry, "configure")?;
            body["instructions"] = instructions.into();
            crate::visor::manager_request(body)?;
        } else if action == 5 {
            if entry["enrolled"] == true {
                return Err("This companion is already enrolled".into());
            }
            if dialog(&args("question", "Enroll companion", "Create a fresh paused bot for this desktop? Credentials stay on this host and the guest keeps network isolation. Resuming still needs local approval."), None)?.is_none() { continue; }
            use std::io::Read;
            let path = crate::credentials::config_path(&crate::credentials::config_dir());
            let file = hypermesh_local_storage::open(
                &path,
                hypermesh_local_storage::Open::Read { private: false },
            )
            .map_err(|_| "Sign in to select a tenant")?;
            let mut text = String::new();
            file.take(16385)
                .read_to_string(&mut text)
                .map_err(|_| "Invalid profile")?;
            if text.len() > 16384 {
                return Err("Invalid profile".into());
            }
            let profile: toml::Value = toml::from_str(&text).map_err(|_| "Invalid profile")?;
            let mut request = scoped(entry, "enroll")?;
            request["tenant"] = profile
                .get("tenant_id")
                .and_then(toml::Value::as_str)
                .ok_or("Missing tenant")?
                .into();
            request["origin"] = crate::pages::API_BASE.into();
            owner_request(request)?;
        } else {
            if dialog(&args("question", "Stop companion", if action == 3 { "Stop this desktop and permanently delete its private home?" } else { "Stop this desktop and retain its private home? Retained homes are never automatically attached to another identity." }), None)?.is_none() { continue; }
            let mut request = scoped(entry, "stop")?;
            request["retain_home"] = (action == 2).into();
            send(entry, request)?;
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selection_preserves_full_scope_and_rejects_incomplete_routes() {
        let entry = json!({"companion":"11111111-1111-4111-8111-111111111111", "session":"22222222-2222-4222-8222-222222222222", "generation":"33333333-3333-4333-8333-333333333333"});
        let request = scoped(&entry, "stop").unwrap();
        for key in ["companion", "session", "generation"] {
            assert_eq!(entry[key], request[key]);
        }
        assert!(scoped(&json!({"session":entry["session"]}), "stop").is_err());
    }
}

fn snapshot_window(frame: &Value, companion: &str) -> Result<(), String> {
    use base64::Engine;
    use x11rb::{
        connection::Connection,
        protocol::{
            xproto::{
                AtomEnum, ConnectionExt, CreateGCAux, CreateWindowAux, EventMask, ImageFormat,
                ImageOrder, PropMode, WindowClass,
            },
            Event,
        },
        wrapper::ConnectionExt as _,
    };
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(frame["png"].as_str().ok_or("Missing desktop frame")?)
        .map_err(|_| "Invalid desktop frame")?;
    if bytes.len() > 700000 {
        return Err("Desktop frame exceeds the view limit".into());
    }
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().map_err(|_| "Invalid desktop PNG")?;
    if reader.info().width > 1280 || reader.info().height > 800 {
        return Err("Desktop dimensions exceed the view limit".into());
    }
    let mut pixels = vec![0; reader.output_buffer_size()];
    let info = reader
        .next_frame(&mut pixels)
        .map_err(|_| "Invalid desktop PNG")?;
    let channels = match info.color_type {
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        _ => return Err("Unsupported desktop image format".into()),
    };
    let (conn, screen_number) = x11rb::connect(None).map_err(|e| e.to_string())?;
    let screen = &conn.setup().roots[screen_number];
    let format = conn
        .setup()
        .pixmap_formats
        .iter()
        .find(|f| f.depth == screen.root_depth)
        .ok_or("Unsupported display format")?;
    let visual = screen
        .allowed_depths
        .iter()
        .flat_map(|d| &d.visuals)
        .find(|v| v.visual_id == screen.root_visual)
        .ok_or("Unsupported display visual")?;
    if format.bits_per_pixel != 32
        || visual.red_mask != 0xff0000
        || visual.green_mask != 0xff00
        || visual.blue_mask != 0xff
    {
        return Err("Unsupported display pixel layout".into());
    }
    let lsb = conn.setup().image_byte_order == ImageOrder::LSB_FIRST;
    let mut data = Vec::with_capacity(info.width as usize * info.height as usize * 4);
    for p in pixels[..info.buffer_size()].chunks_exact(channels) {
        let value = (u32::from(p[0]) << 16) | (u32::from(p[1]) << 8) | u32::from(p[2]);
        data.extend_from_slice(&if lsb {
            value.to_le_bytes()
        } else {
            value.to_be_bytes()
        });
    }
    let window = conn.generate_id().map_err(|e| e.to_string())?;
    let gc = conn.generate_id().map_err(|e| e.to_string())?;
    conn.create_window(
        screen.root_depth,
        window,
        screen.root,
        0,
        0,
        info.width as u16,
        info.height as u16,
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &CreateWindowAux::new().event_mask(EventMask::EXPOSURE | EventMask::KEY_PRESS),
    )
    .map_err(|e| e.to_string())?;
    conn.create_gc(gc, window, &CreateGCAux::new())
        .map_err(|e| e.to_string())?;
    let title = format!("Companion {companion} — desktop snapshot (view only)");
    conn.change_property8(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        title.as_bytes(),
    )
    .map_err(|e| e.to_string())?;
    let protocols = conn
        .intern_atom(false, b"WM_PROTOCOLS")
        .map_err(|e| e.to_string())?
        .reply()
        .map_err(|e| e.to_string())?
        .atom;
    let close = conn
        .intern_atom(false, b"WM_DELETE_WINDOW")
        .map_err(|e| e.to_string())?
        .reply()
        .map_err(|e| e.to_string())?
        .atom;
    conn.change_property32(
        PropMode::REPLACE,
        window,
        protocols,
        AtomEnum::ATOM,
        &[close],
    )
    .map_err(|e| e.to_string())?;
    conn.map_window(window).map_err(|e| e.to_string())?;
    conn.flush().map_err(|e| e.to_string())?;
    loop {
        match conn.wait_for_event().map_err(|e| e.to_string())? {
            Event::Expose(_) => {
                let stride = info.width as usize * 4;
                for (row, pixels) in data.chunks(stride * 8).enumerate() {
                    conn.put_image(
                        ImageFormat::Z_PIXMAP,
                        window,
                        gc,
                        info.width as u16,
                        (pixels.len() / stride) as u16,
                        0,
                        (row * 8) as i16,
                        0,
                        screen.root_depth,
                        pixels,
                    )
                    .map_err(|e| e.to_string())?;
                }
                conn.flush().map_err(|e| e.to_string())?;
            }
            Event::KeyPress(_) | Event::DestroyNotify(_) => break,
            Event::ClientMessage(message) if message.data.as_data32()[0] == close => break,
            _ => {}
        }
    }
    Ok(())
}
