use super::*;

async fn resolve_peripheral(device_id: &str) -> Result<Peripheral, String> {
    init_adapter().await?;
    {
        let state = BLE.lock().await;
        if let Some(p) = state.peripherals.get(device_id) {
            return Ok(p.clone());
        }
    };
    let adapter = super::adapter::current()
        .await
        .ok_or("Adapter not initialized")?;

    let peris = adapter
        .peripherals()
        .await
        .map_err(|e| format!("list peripherals: {e}"))?;
    for p in peris {
        let id = id_to_string(&p.id());
        if id == device_id {
            let mut state = BLE.lock().await;
            state.peripherals.insert(id, p.clone());
            return Ok(p);
        }
    }
    Err(format!(
        "The selected Bluetooth entry is no longer available; scan again and select it explicitly ({device_id})"
    ))
}

/// Whether B4S may release the shared OS-level Bluetooth link.
///
/// BlueZ's `Device1.Disconnect` tears down every bearer and profile, including
/// an active A2DP/HFP audio stream. On Linux B4S therefore leaves the OS link
/// alone and only detaches its own control session; Windows and macOS keep the
/// previous reset behavior.
fn should_release_os_link() -> bool {
    !cfg!(target_os = "linux")
}

async fn release_os_link(peripheral: &Peripheral) {
    if should_release_os_link() {
        let _ = peripheral.disconnect().await;
    } else {
        log::debug!("Keeping the shared BlueZ link up to preserve active audio profiles");
    }
}

pub async fn connect(app: AppHandle, device_id: String) -> Result<BleDevice, BleError> {
    let _attempt = CONNECT_ATTEMPT
        .try_lock()
        .map_err(|_| BleError::ConnectionAttemptInProgress)?;
    // Public product metadata supplies recognition, not a command transport.
    // Reject before disconnecting a working device or probing an unknown GATT.
    {
        let state = BLE.lock().await;
        let device = state
            .devices
            .get(&device_id)
            .ok_or(BleError::DeviceUnavailable)?;
        log::info!(
            "Connect request: id={device_id} name={:?} address={} model={:?} support={:?} advertisedServices={:?}",
            device.name,
            device.address,
            device.model_name,
            device.support,
            device.advertised_services
        );
        if device
            .device_profile
            .connection
            .as_ref()
            .map(|connection| connection.transport)
            != Some(crate::catalog::ControlTransport::BleGatt)
        {
            return Err(BleError::UnsupportedControlTransport);
        }
        if device.device_profile.protocol == protocol::ProtocolFamily::Unknown {
            return Err(BleError::ProtocolUnconfigured);
        }
    }
    let _ = scanning::stop_scan(app.clone()).await;

    // If already connected to something, disconnect cleanly first
    {
        let state = BLE.lock().await;
        if state.connected_id.is_some() {
            drop(state);
            let _ = disconnect(app.clone()).await;
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
    }

    let (attempt_token, mut attempt_lease, previous_peripheral, session_tasks) = {
        let mut state = BLE.lock().await;
        state.mock = false;
        let previous_peripheral = state.session.take_peripheral();
        let session_tasks = state.reset_link();
        let attempt_token = state.session.token();
        let attempt_lease = state.session.lease(attempt_token);
        (
            attempt_token,
            attempt_lease,
            previous_peripheral,
            session_tasks,
        )
    };
    super::runtime::join_session_tasks(session_tasks).await;
    if let Some(peripheral) = previous_peripheral {
        release_os_link(&peripheral).await;
    }

    let _ = app.emit(
        "ble://connecting",
        &ConnectingState {
            contract_version: 2,
            device_id: device_id.clone(),
            session_id: attempt_token.id(),
        },
    );
    let result = tokio::select! {
        biased;
        _ = attempt_lease.cancelled() => Err(BleError::SessionCancelled),
        result = connect_one(app.clone(), device_id.clone(), attempt_token) => {
            result.map_err(BleError::Operation)
        },
    };
    match result {
        Ok(device) => Ok(device),
        Err(error) => {
            let (peripheral, session_tasks) = {
                let mut state = BLE.lock().await;
                if !state.session.accepts(attempt_token) {
                    return Err(BleError::SessionCancelled);
                }
                let peripheral = state.session.take_peripheral();
                state.connected_id = None;
                let session_tasks = state.reset_link();
                state.peripherals.remove(&device_id);
                (peripheral, session_tasks)
            };
            super::runtime::join_session_tasks(session_tasks).await;
            if let Some(peripheral) = peripheral {
                release_os_link(&peripheral).await;
            } else if let Ok(peripheral) = resolve_peripheral(&device_id).await {
                release_os_link(&peripheral).await;
            }
            Err(error)
        }
    }
}

async fn connect_one(
    app: AppHandle,
    device_id: String,
    token: crate::device::session::SessionToken,
) -> Result<BleDevice, String> {
    let peripheral = resolve_peripheral(&device_id).await?;
    {
        let mut state = BLE.lock().await;
        if !state.session.set_peripheral(token, peripheral.clone()) {
            return Err("Connection attempt was cancelled".into());
        }
    }
    let mut first_connect = handshake::Handshake::new(30_000);

    // Do not reset a shared OS link on Linux: BlueZ disconnects audio profiles too.
    if should_release_os_link() && peripheral.is_connected().await.unwrap_or(false) {
        release_os_link(&peripheral).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
    }

    peripheral
        .connect()
        .await
        .map_err(|e| format!("Connect failed: {e}"))?;
    first_connect.on_connected();

    // Small delay then discover — Windows needs this after reconnect
    tokio::time::sleep(Duration::from_millis(250)).await;

    peripheral
        .discover_services()
        .await
        .map_err(|e| format!("Service discovery: {e}"))?;
    first_connect.on_services_discovered();
    ensure_session(token).await?;

    // Diagnostics: what this exact OS entry actually exposes. A Windows install
    // often lists the same earbuds twice (audio endpoint vs LE control entry);
    // the control entry is the one carrying the reviewed service/characteristics.
    let discovered_services: Vec<String> = peripheral
        .services()
        .iter()
        .map(|service| service.uuid.to_string())
        .collect();
    let discovered_characteristics: Vec<String> = peripheral
        .characteristics()
        .iter()
        .map(|characteristic| format!("{} {:?}", characteristic.uuid, characteristic.properties))
        .collect();
    log::info!(
        "Entry {device_id} services ({}) {discovered_services:?}",
        discovered_services.len()
    );
    log::info!("Entry {device_id} characteristics {discovered_characteristics:?}");

    // Keep fresh handle in map
    {
        let mut state = BLE.lock().await;
        state
            .peripherals
            .insert(device_id.clone(), peripheral.clone());
    }

    let device_preview = BLE.lock().await.devices.get(&device_id).cloned();
    let connection = device_preview
        .as_ref()
        .and_then(|device| device.device_profile.connection.clone())
        .ok_or("No reviewed connection profile")?;
    let service_uuid = uuid::Uuid::parse_str(
        connection
            .service_uuid
            .as_deref()
            .ok_or("Missing reviewed service UUID")?,
    )
    .map_err(|error| error.to_string())?;
    if !peripheral
        .services()
        .iter()
        .any(|service| service.uuid == service_uuid)
    {
        return Err(format!(
            "Reviewed control service is missing on this entry ({} services discovered; this may be the audio entry, try the other scan entry)",
            discovered_services.len()
        ));
    }
    let write_uuid = uuid::Uuid::parse_str(
        connection
            .write_uuid
            .as_deref()
            .ok_or("Missing reviewed write UUID")?,
    )
    .map_err(|error| error.to_string())?;
    let notify_uuid = uuid::Uuid::parse_str(
        connection
            .notify_uuid
            .as_deref()
            .ok_or("Missing reviewed notify UUID")?,
    )
    .map_err(|error| error.to_string())?;
    let characteristics = peripheral.characteristics();
    let has_write = characteristics.iter().any(|characteristic| {
        characteristic.uuid == write_uuid
            && characteristic
                .properties
                .intersects(CharPropFlags::WRITE | CharPropFlags::WRITE_WITHOUT_RESPONSE)
    });
    let has_notify = characteristics.iter().any(|characteristic| {
        characteristic.uuid == notify_uuid
            && characteristic.properties.contains(CharPropFlags::NOTIFY)
    });
    if !has_write || !has_notify {
        return Err(
            "Reviewed control characteristics are missing or have incompatible properties".into(),
        );
    }
    {
        let mut state = BLE.lock().await;
        state.has_write_uuid = true;
        state.has_notify_uuid = true;
        state.touch_link();
    }
    ensure_session(token).await?;

    // Subscribe to the profile's notify characteristic.
    subscribe_notifications(app.clone(), peripheral.clone(), device_id.clone(), token).await?;
    first_connect.on_notifications_enabled();
    ensure_session(token).await?;

    if connection.init_state_query {
        write_raw(&peripheral, first_connect.init_payload()).await?;
    }
    ensure_session(token).await?;
    // Select the reviewed framing once; OS write completion never chooses it.
    if !connection.handshake.is_empty() {
        write_bytes(&peripheral, &connection.handshake).await?;
    }
    {
        let mut state = BLE.lock().await;
        if !state.session.accepts(token) {
            return Err("Connection attempt was cancelled".into());
        }
        // Diagnostic means write accepted, not device ready.
        state.handshake_ok = !connection.handshake.is_empty();
        state.touch_link();
    }

    if let Some(device) = device_preview.as_ref() {
        run_startup_queries(&peripheral, device, token).await?;
    }
    // Publish only if this attempt has not been cancelled or superseded.
    let mut state = BLE.lock().await;
    let device = publish_connected_device(&mut state, &device_id, token)?;
    drop(state);

    emit_connection_state(&app).await;
    // Poll battery + link health while connected
    let app_h = app.clone();
    let poll_id = device_id.clone();
    let mut lease = BLE.lock().await.session.lease(token);
    let poller = tokio::spawn(async move {
        for i in 0..40 {
            tokio::select! {
                biased;
                _ = lease.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_secs(if i < 5 { 2 } else { 10 })) => {},
            }
            let still = {
                let s = BLE.lock().await;
                s.session.accepts(token) && s.connected_id.as_ref() == Some(&poll_id)
            };
            if !still {
                break;
            }
            let can_query = {
                let state = BLE.lock().await;
                state.devices.get(&poll_id).is_some_and(|device| {
                    crate::device::capability::authorize_control(&device.device_profile).is_ok()
                })
            };
            if can_query {
                if let Ok(p) = resolve_peripheral(&poll_id).await {
                    tokio::select! {
                        biased;
                        _ = lease.cancelled() => break,
                        _ = send_battery_queries(&p) => {},
                    }
                }
            }
            emit_connection_state(&app_h).await;
        }
    });
    let mut state = BLE.lock().await;
    if !state.session.register_battery_poller(token, poller) {
        return Err("Connection session changed before battery polling started".into());
    }
    Ok(device)
}

/// Query every reviewed state the profile authorizes. Used after connecting and
/// after a successful restore, where the app re-reads all state (`BA01`).
/// Post-connect battery queries keep the canonical BA02 frame.
pub(super) async fn run_startup_queries(
    peripheral: &Peripheral,
    device: &BleDevice,
    token: crate::device::session::SessionToken,
) -> Result<(), String> {
    let model = device
        .model_id
        .as_ref()
        .and_then(|id| protocol::catalog_json().into_iter().find(|m| &m.id == id));
    for query in crate::device::initialization::plan_for(model.as_ref(), &device.device_profile) {
        ensure_session(token).await?;
        if matches!(query, crate::device::initialization::StartupQuery::Battery) {
            let _ = send_battery_queries(peripheral).await;
        } else if let Some(command) = crate::device::initialization::command_for(query) {
            let _ = write_command(peripheral, command).await;
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    Ok(())
}

fn publish_connected_device(
    state: &mut super::runtime::BleInner,
    device_id: &str,
    token: crate::device::session::SessionToken,
) -> Result<BleDevice, String> {
    if !state.session.accepts(token) {
        return Err("Connection attempt was cancelled".into());
    }
    let device = state
        .devices
        .get_mut(device_id)
        .ok_or_else(|| "Selected Bluetooth entry disappeared during connection".to_string())?;
    device.connected = true;
    let device = device.clone();

    state.snapshot.device_id = Some(device_id.to_owned());
    state.snapshot.model_id = device.model_id.clone();
    state.connected_id = Some(device_id.to_owned());
    state.touch_link();
    Ok(device)
}

async fn subscribe_notifications(
    app: AppHandle,
    peripheral: Peripheral,
    device_id: String,
    token: crate::device::session::SessionToken,
) -> Result<(), String> {
    let connection = BLE
        .lock()
        .await
        .devices
        .get(&device_id)
        .and_then(|device| device.device_profile.connection.clone())
        .ok_or("Missing connection profile")?;
    let framing = connection.framing;
    let init_state_query = connection.init_state_query;
    if framing == crate::catalog::WireFraming::Unresolved {
        return Err("Connection framing is unresolved".into());
    }
    let notify_uuid = uuid::Uuid::parse_str(
        connection
            .notify_uuid
            .as_deref()
            .ok_or("Missing notify UUID")?,
    )
    .map_err(|error| error.to_string())?;
    let write_uuid = uuid::Uuid::parse_str(
        connection
            .write_uuid
            .as_deref()
            .ok_or("Missing write UUID")?,
    )
    .map_err(|error| error.to_string())?;
    let chars = peripheral.characteristics();

    let ch = chars
        .iter()
        .find(|characteristic| {
            characteristic.uuid == notify_uuid
                && characteristic.properties.contains(CharPropFlags::NOTIFY)
        })
        .cloned()
        .ok_or_else(|| {
            "Reviewed NOTIFY characteristic is missing or does not support notifications"
                .to_string()
        })?;

    // Subscribe can immediately trigger the Ultra's initial battery reports.
    // Create the receiver first so those reports are buffered during setup.
    let mut stream = peripheral
        .notifications()
        .await
        .map_err(|e| format!("notifications stream: {e}"))?;

    // Retry subscribe once after re-discover (stale handles after disconnect)
    let subscribe_result = peripheral.subscribe(&ch).await;
    let subscribe_result = match subscribe_result {
        Err(e) => {
            log::warn!("Subscribe first try failed ({e}), rediscover + retry");
            tokio::time::sleep(Duration::from_millis(200)).await;
            let _ = peripheral.discover_services().await;
            let chars2 = peripheral.characteristics();
            let ch2 = chars2
                .iter()
                .find(|c| c.uuid == notify_uuid && c.properties.contains(CharPropFlags::NOTIFY))
                .cloned()
                .ok_or_else(|| format!("Reviewed NOTIFY characteristic disappeared ({e})"))?;
            peripheral.subscribe(&ch2).await.map(|_| ch2)
        }
        Ok(()) => Ok(ch),
    };
    let ch = subscribe_result.map_err(|e| format!("Subscribe failed: {e}"))?;
    log::info!("Subscribed notify {}", ch.uuid);

    let has_write = chars.iter().any(|characteristic| {
        characteristic.uuid == write_uuid
            && characteristic
                .properties
                .intersects(CharPropFlags::WRITE | CharPropFlags::WRITE_WITHOUT_RESPONSE)
    });
    if !has_write {
        return Err("Reviewed WRITE characteristic is missing or incompatible".into());
    }

    {
        let mut state = BLE.lock().await;
        state.notify_char = Some(ch.uuid.to_string());
        state.has_notify_uuid = true;
        state.has_write_uuid = true;
        state.touch_link();
    }

    let mut lease = BLE.lock().await.session.lease(token);
    let task = tokio::spawn(async move {
        let mut receivers = HashMap::<uuid::Uuid, protocol::receiver::NotificationReceiver>::new();
        loop {
            let n = tokio::select! {
                biased;
                _ = lease.cancelled() => break,
                item = stream.next() => match item { Some(item) => item, None => break },
            };
            if !BLE.lock().await.session.accepts(token) {
                break;
            }
            log::info!("Notify {} : {:02X?}", n.uuid, n.value);
            // Init-state text is a separate handshake message, not an AA frame.
            let is_init_reply = init_state_query
                && std::str::from_utf8(&n.value)
                    .map(|text| {
                        matches!(
                            text.trim().to_ascii_lowercase().as_str(),
                            "init state" | "already configured"
                        )
                    })
                    .unwrap_or(false);
            if is_init_reply {
                handle_notification(&app, &n.value, &device_id, token).await;
                continue;
            }
            let receiver = receivers
                .entry(n.uuid)
                .or_insert_with(|| protocol::receiver::NotificationReceiver::new(framing));
            for frame in receiver.push(&n.value, std::time::Instant::now()) {
                handle_notification(&app, &frame, &device_id, token).await;
            }
        }
        log::info!("Notification stream ended");
    });

    let mut state = BLE.lock().await;
    if !state.session.register_notification(token, task) {
        return Err(
            "Device session was cancelled before notification ownership was registered".into(),
        );
    }

    Ok(())
}

async fn handle_notification(
    app: &AppHandle,
    data: &[u8],
    device_id: &str,
    token: crate::device::session::SessionToken,
) {
    // Track RX for link health — strongest proof of a real device link
    {
        let mut state = BLE.lock().await;
        if !state.session.accepts(token) {
            return;
        }
        state.diagnostics.record_rx(data, now_ms());
        state.touch_link();
    }
    let _ = app.emit("ble://link", &get_connection_state().await.link);

    let (last_anc, family) = {
        let state = BLE.lock().await;
        if !state.session.accepts(token) {
            return;
        }
        let family = state
            .devices
            .get(device_id)
            .map(|device| device.device_profile.protocol)
            .unwrap_or(protocol::ProtocolFamily::Unknown);
        (state.last_anc, family)
    };

    // The profile-scoped receiver has already decoded only this framing.
    let frames = [data.to_vec()];
    let mut any_decoded = false;
    for frame in &frames {
        match protocol::Frame::decode_notify(frame) {
            Ok(fr) => match protocol::decode_frame(family, &fr, last_anc) {
                Ok(event) => {
                    log::info!("DeviceEvent: {:?}", event);
                    {
                        let mut state = BLE.lock().await;
                        if !state.session.accepts(token) {
                            return;
                        }
                        state.snapshot.device_id = Some(device_id.to_string());
                        state.snapshot.model_id = state
                            .devices
                            .get(device_id)
                            .and_then(|device| device.model_id.clone());
                        state.snapshot.observe(fr.cmd, &event, now_ms());
                        let _ = app.emit("device://snapshot", &state.snapshot);
                        let _ = OBSERVATIONS.send(crate::device::confirmation::StateObservation {
                            session: token,
                            opcode: fr.cmd,
                            event: event.clone(),
                        });
                    }
                    apply_event(event, token, fr.cmd).await;
                    any_decoded = true;
                }
                Err(e) => log::debug!("Decode skip: {e}  raw={:02X?}", frame),
            },
            Err(e) => log::debug!("Frame skip: {e}  raw={:02X?}", frame),
        }
    }

    if !any_decoded {
        log::debug!(
            "Notification did not produce a recognized device state: {:02X?}",
            data
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_scan_entry_cannot_be_published_as_a_synthetic_device() {
        let mut runtime = super::super::runtime::BleInner::new();
        let token = runtime.session.token();

        let result = publish_connected_device(&mut runtime, "disappeared-entry", token);

        assert!(result.is_err());
        assert!(runtime.connected_id.is_none());
        assert!(runtime.snapshot.device_id.is_none());
    }

    #[test]
    fn linux_keeps_the_shared_device_link_up() {
        assert_eq!(should_release_os_link(), !cfg!(target_os = "linux"));
    }
}

async fn apply_event(event: DeviceEvent, token: crate::device::session::SessionToken, opcode: u8) {
    let mut state = BLE.lock().await;
    if !state.session.accepts(token) {
        return;
    }
    match &event {
        DeviceEvent::Battery(partial) => {
            // Packet identity distinguishes independent reports; zero is a value.
            match opcode {
                0x02 => {
                    state.battery.left = partial.left;
                    state.battery.right = partial.right;
                    state.battery.left_charging = partial.left_charging;
                    state.battery.right_charging = partial.right_charging;
                }
                0x27 => {
                    state.battery.case = partial.case;
                    state.battery.case_charging = partial.case_charging;
                }
                _ => return,
            }
        }
        DeviceEvent::Anc { mode, .. } => {
            // Only update last_anc + UI when mode actually changes (avoid flicker)
            let prev = state.last_anc;
            state.last_anc = Some(*mode);
            if prev != Some(*mode) {
                log::info!("ANC mode → {:?}", mode);
            }
        }
        DeviceEvent::GestureProtocolV2(v2) => {
            if *v2 {
                log::warn!("Firmware reports gesture contract V2; legacy BA22 writes are blocked");
            }
            state.gesture_v2 = Some(*v2);
        }
        DeviceEvent::SpatialMode(_) => {}
        DeviceEvent::WriteStatus { .. } => {}
        DeviceEvent::EqIndex(_)
        | DeviceEvent::Eq(_)
        | DeviceEvent::GameMode(_)
        | DeviceEvent::BassBoost(_)
        | DeviceEvent::Ldac(_)
        | DeviceEvent::HearingProtection { .. }
        | DeviceEvent::GestureConfig { .. }
        | DeviceEvent::InEar(_)
        | DeviceEvent::Multipoint(_)
        | DeviceEvent::RestoreAvailable(_)
        | DeviceEvent::RestoreResult(_)
        | DeviceEvent::AdaptiveLr(_)
        | DeviceEvent::WindNoise(_)
        | DeviceEvent::Unknown { .. } => {}
    }
}

pub async fn disconnect(app: AppHandle) -> Result<(), String> {
    // Invalidate first, including a connection that has not published its ID.
    // No old notification can mutate state during the asynchronous OS cleanup.
    let (id, peripheral, token, session_tasks) = {
        let mut state = BLE.lock().await;
        let id = state.connected_id.take();
        let peripheral = state
            .session
            .take_peripheral()
            .or_else(|| id.as_ref().and_then(|id| state.peripherals.remove(id)));
        let id = id.or_else(|| {
            peripheral
                .as_ref()
                .map(|peripheral| id_to_string(&peripheral.id()))
        });
        if let Some(id) = id.as_ref() {
            state.peripherals.remove(id);
        }
        if let Some(device) = id.as_ref().and_then(|id| state.devices.get_mut(id)) {
            device.connected = false;
        }
        state.battery = BatteryState::default();
        state.last_anc = None;
        let session_tasks = state.reset_link();
        (id, peripheral, state.session.token(), session_tasks)
    };
    super::runtime::join_session_tasks(session_tasks).await;
    if let Some(p) = peripheral {
        let notify_uuid = if let Some(id) = id.as_ref() {
            BLE.lock()
                .await
                .devices
                .get(id)
                .and_then(|device| device.device_profile.connection.as_ref())
                .and_then(|connection| connection.notify_uuid.as_deref())
                .and_then(|value| uuid::Uuid::parse_str(value).ok())
        } else {
            None
        };
        if let Some(notify_uuid) = notify_uuid {
            if let Some(characteristic) = p.characteristics().iter().find(|c| c.uuid == notify_uuid)
            {
                let _ = p.unsubscribe(characteristic).await;
            }
        }
        release_os_link(&p).await;
    }
    // A new connection may have started while the OS was cleaning up.
    if BLE.lock().await.session.accepts(token) {
        emit_connection_state(&app).await;
    }
    Ok(())
}

/// Request earbud battery and, for the BP1 family, the independent case report.
async fn send_battery_queries(peripheral: &Peripheral) -> Result<(), String> {
    write_command(peripheral, protocol::Command::QueryBattery).await?;
    let id = id_to_string(&peripheral.id());
    let query_case = {
        let state = BLE.lock().await;
        state.devices.get(&id).is_some_and(|device| {
            matches!(
                device.device_profile.protocol,
                protocol::ProtocolFamily::Bp1Pro | protocol::ProtocolFamily::Bp1Ultra
            )
        })
    };
    if query_case {
        tokio::time::sleep(Duration::from_millis(80)).await;
        // EarFunctionShowPresenter.d uses BA27. Use this model's normal framing;
        // failure to read the case must not discard a valid earbud report.
        if let Err(error) = write_command(peripheral, protocol::Command::QueryCaseBattery).await {
            log::debug!("Case battery query unavailable: {error}");
        }
    }
    Ok(())
}

/// Explicit refresh requests the earbud/case reports and waits for notifications.
pub async fn query_battery() -> Result<BatteryState, String> {
    {
        let state = BLE.lock().await;
        if state.mock {
            return Ok(state.battery.clone());
        }
    }
    with_connected_peripheral(|peripheral| {
        Box::pin(async move {
            let token = BLE.lock().await.session.token();
            let mut replies = OBSERVATIONS.subscribe();
            send_battery_queries(&peripheral).await?;
            let observation = crate::device::confirmation::await_state(
                &mut replies,
                token,
                crate::device::confirmation::ExpectedState::Battery,
            )
            .await?;
            if let DeviceEvent::Battery(mut battery) = observation.event {
                let state = BLE.lock().await;
                battery.case = state.battery.case;
                battery.case_charging = state.battery.case_charging;
                Ok(battery)
            } else {
                Err("Battery readback did not contain battery state".into())
            }
        })
    })
    .await
    .map_err(|error| error.to_string())
}

// ---------------------------------------------------------------------------
// Queries / emit
// ---------------------------------------------------------------------------
