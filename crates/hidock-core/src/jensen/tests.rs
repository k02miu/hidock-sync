use std::collections::VecDeque;

use super::*;

#[derive(Default)]
struct Mock {
    reads: VecDeque<Vec<u8>>,
    writes: Vec<Vec<u8>>,
}

impl Mock {
    fn replying(reads: impl IntoIterator<Item = Vec<u8>>) -> Device<Self> {
        Device::new(Self {
            reads: reads.into_iter().collect(),
            writes: Vec::new(),
        })
    }
}

impl Transport for Mock {
    fn send(&mut self, bytes: &[u8], _: Duration) -> Result<(), Error> {
        self.writes.push(bytes.to_vec());
        Ok(())
    }

    fn receive(&mut self, _: Duration) -> Result<Vec<u8>, Error> {
        self.reads.pop_front().ok_or(Error::Timeout)
    }
}

fn frame(command: u16, sequence: u32, body: &[u8], padding: u8) -> Vec<u8> {
    let mut bytes = vec![0x12, 0x34];
    bytes.extend(command.to_be_bytes());
    bytes.extend(sequence.to_be_bytes());
    bytes.extend((u32::from(padding) << 24 | body.len() as u32).to_be_bytes());
    bytes.extend(body);
    bytes.extend(vec![0; padding.into()]);
    bytes
}

const NAME: &str = "2026Jan01-120000-Rec00.hda";

fn recording(size: u32) -> Recording {
    Recording {
        name: NAME.into(),
        size,
        version: 5,
        signature: [0xa5; 16],
    }
}

fn entry(recording: &Recording) -> Vec<u8> {
    let mut bytes = vec![recording.version];
    let name_len = (recording.name.len() as u32 + 1).to_be_bytes();
    bytes.extend(&name_len[1..]);
    bytes.extend(recording.name.as_bytes());
    bytes.push(0);
    bytes.extend(recording.size.to_be_bytes());
    bytes.extend([0; 6]);
    bytes.extend(recording.signature);
    bytes
}

const ABC_SHA256: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
const ABC_MD5: &str = "900150983cd24fb0d6963f7d28e17f72";

fn deletion_replies() -> Vec<Vec<u8>> {
    let catalog = entry(&recording(3));
    vec![
        frame(1, 1, b"\0\x01\x04\x07serial\0", 0),
        frame(0x001d, 2, &[], 0),
        frame(6, 3, &1_u32.to_be_bytes(), 0),
        frame(4, 4, &catalog, 0),
        frame(0x001d, 5, &[], 0),
        frame(5, 6, b"a", 0),
        frame(5, 6, b"bc", 0),
        frame(6, 7, &1_u32.to_be_bytes(), 0),
        frame(4, 8, &catalog, 0),
        frame(0x001d, 9, &[], 0),
    ]
}

fn delete_count(device: &Device<Mock>) -> usize {
    device
        .transport
        .writes
        .iter()
        .filter(|request| request[2..4] == [0, 7])
        .count()
}

fn active_recording_reply(sequence: u32) -> Vec<u8> {
    let other = "2026Jan01-120000-Rec01.hda";
    let mut recording = vec![0, other.len() as u8];
    recording.extend(other.as_bytes());
    recording.extend([0, 30, 0]);
    frame(0x001d, sequence, &recording, 0)
}

#[test]
fn delete_verified_sends_only_the_exact_filename_after_hash_and_idle_checks() {
    let mut replies = deletion_replies();
    replies.push(frame(7, 10, &[0], 0));
    let mut device = Mock::replying(replies);

    device
        .delete_verified_if(NAME, 3, ABC_SHA256, ABC_MD5, || true)
        .unwrap();

    assert_eq!(device.transport.writes[5], frame(5, 6, NAME.as_bytes(), 0));
    assert_eq!(device.transport.writes[8], frame(0x001d, 9, &[], 0));
    assert_eq!(device.transport.writes[9], frame(7, 10, NAME.as_bytes(), 0));
    assert_eq!(device.transport.writes.len(), 10);
    assert_eq!(delete_count(&device), 1);
}

#[test]
fn deletion_rejects_a_path_or_malformed_proof_before_usb() {
    let mut device = Mock::replying([]);
    assert!(matches!(
        device.delete_verified_if("../bad.hda", 3, ABC_SHA256, ABC_MD5, || true),
        Err(Error::InvalidName)
    ));
    assert!(matches!(
        device.delete_verified_if(NAME, 3, ABC_SHA256, "bad", || true),
        Err(Error::InvalidDeletionProof)
    ));
    assert!(matches!(
        device.delete_verified_if(NAME, 0, ABC_SHA256, ABC_MD5, || true),
        Err(Error::InvalidDeletionProof)
    ));
    assert!(device.transport.writes.is_empty());
}

#[test]
fn deletion_rejects_other_firmware_or_any_active_recording() {
    let mut device = Mock::replying([frame(1, 1, b"\0\x01\x04\x06serial\0", 0)]);
    assert!(matches!(
        device.delete_verified_if(NAME, 3, ABC_SHA256, ABC_MD5, || true),
        Err(Error::UnsupportedDeletionFirmware)
    ));
    assert_eq!(device.transport.writes.len(), 1);

    for (index, sequence) in [(1, 2), (9, 9)] {
        let mut replies = deletion_replies();
        replies[index] = active_recording_reply(sequence);
        let mut device = Mock::replying(replies);
        assert!(matches!(
            device.delete_verified_if(NAME, 3, ABC_SHA256, ABC_MD5, || true),
            Err(Error::DeletionWhileRecording)
        ));
        assert_eq!(delete_count(&device), 0);
    }
}

#[test]
fn deletion_rejects_missing_wrong_size_and_changed_catalog_entries() {
    let mut device = Mock::replying(deletion_replies());
    assert!(matches!(
        device.delete_verified_if("other.hda", 3, ABC_SHA256, ABC_MD5, || true),
        Err(Error::DeletionMissing)
    ));
    assert_eq!(delete_count(&device), 0);

    let mut device = Mock::replying(deletion_replies());
    assert!(matches!(
        device.delete_verified_if(NAME, 4, ABC_SHA256, ABC_MD5, || true),
        Err(Error::DeletionCatalogMismatch)
    ));
    assert_eq!(delete_count(&device), 0);

    let mut replies = deletion_replies();
    replies[8] = frame(4, 8, &entry(&recording(4)), 0);
    let mut device = Mock::replying(replies);
    assert!(matches!(
        device.delete_verified_if(NAME, 3, ABC_SHA256, ABC_MD5, || true),
        Err(Error::DeletionCatalogMismatch)
    ));
    assert_eq!(delete_count(&device), 0);
}

#[test]
fn deletion_requires_both_hashes_to_match_the_downloaded_bytes() {
    let wrong_sha256 = "0".repeat(64);
    let wrong_md5 = "0".repeat(32);
    for (sha256, md5) in [
        (wrong_sha256.as_str(), ABC_MD5),
        (ABC_SHA256, wrong_md5.as_str()),
    ] {
        let mut device = Mock::replying(deletion_replies());
        assert!(matches!(
            device.delete_verified_if(NAME, 3, sha256, md5, || true),
            Err(Error::DeletionHashMismatch)
        ));
        assert_eq!(delete_count(&device), 0);
    }
}

#[test]
fn deletion_never_retries_after_an_unconfirmed_or_rejected_ack() {
    for response in [None, Some(vec![0, 0]), Some(vec![1])] {
        let mut replies = deletion_replies();
        if let Some(response) = &response {
            replies.push(frame(7, 10, response, 0));
        }
        let mut device = Mock::replying(replies);
        let result = device.delete_verified_if(NAME, 3, ABC_SHA256, ABC_MD5, || true);
        if response == Some(vec![1]) {
            assert!(matches!(result, Err(Error::DeletionRejected(1))));
        } else {
            assert!(matches!(result, Err(Error::UnconfirmedDeletion(_))));
            assert!(matches!(device.info(), Err(Error::ReopenRequired)));
        }
        assert_eq!(delete_count(&device), 1);
    }
}

#[test]
fn deletion_checks_authorization_after_verification_and_never_sends_if_revoked() {
    let mut device = Mock::replying(deletion_replies());
    assert!(matches!(
        device.delete_verified_if(NAME, 3, ABC_SHA256, ABC_MD5, || false),
        Err(Error::DeletionNotAuthorized)
    ));
    assert_eq!(
        device.transport.writes.last(),
        Some(&frame(0x001d, 9, &[], 0))
    );
    assert_eq!(delete_count(&device), 0);
}

#[test]
fn info_handles_split_header_zlp_and_unrelated_frame() {
    let mut wire = frame(1, 31, b"unrelated", 2);
    wire.extend(frame(1, 1, b"\0\x01\x04\x07serial\0", 3));
    let mut device = Mock::replying([wire[..5].to_vec(), vec![], wire[5..].to_vec()]);
    let info = device.info().unwrap();
    assert_eq!(
        info,
        DeviceInfo {
            firmware: [1, 4, 7],
            serial: "serial".into()
        }
    );
    assert_eq!(device.transport.writes, vec![frame(1, 1, &[], 0)]);
}

#[test]
fn snapshot_decodes_read_only_p1_telemetry() {
    let mut recording = vec![1, NAME.len() as u8];
    recording.extend(NAME.as_bytes());
    recording.extend([0, 30, 0]);
    let storage: Vec<_> = [1024_u32, 4096, 0, 99]
        .into_iter()
        .flat_map(u32::to_be_bytes)
        .collect();
    let settings: Vec<_> = [1_u32, 2, 2, 1]
        .into_iter()
        .flat_map(u32::to_be_bytes)
        .collect();
    let mut device = Mock::replying([
        frame(1, 1, b"\0\x01\x04\x07serial\0", 0),
        frame(0x001d, 2, &recording, 0),
        frame(6, 3, &12_u32.to_be_bytes(), 0),
        frame(0x1004, 4, &[1, 82, 0, 0, 0, 0], 0),
        frame(0x0010, 5, &storage, 0),
        frame(0x001f, 6, &2_u32.to_be_bytes(), 0),
        frame(0x000b, 7, &settings, 0),
    ]);
    assert_eq!(
        device.snapshot().unwrap(),
        DeviceSnapshot {
            firmware: "1.4.7".into(),
            recording: "active".into(),
            recording_seconds: Some(30),
            recording_kind: Some(1),
            count: Some(12),
            battery_percent: Some(82),
            battery_state: Some("charging".into()),
            storage_total_bytes: Some(4 * 1024 * 1024 * 1024),
            storage_free_bytes: Some(1024 * 1024 * 1024),
            quality: Some("normal".into()),
            auto_record: Some(true),
            notification: Some(false),
        }
    );
    let commands = [1, 0x001d, 6, 0x1004, 0x0010, 0x001f, 0x000b];
    let requests: Vec<_> = commands
        .into_iter()
        .enumerate()
        .map(|(index, command)| frame(command, (index + 1) as u32, &[], 0))
        .collect();
    assert_eq!(device.transport.writes, requests);
}

#[test]
fn snapshot_preserves_partial_data_and_stops_after_optional_timeout() {
    let mut device = Mock::replying([
        frame(1, 1, b"\0\x01\x04\x07serial\0", 0),
        frame(0x001d, 2, &[], 0),
        frame(6, 3, &[0], 0), // Fully consumed, but not a valid count.
        frame(0x1004, 4, &[2, 100, 0, 0, 0, 0], 0),
        // Storage is unanswered, leaving this session unavailable for other requests.
    ]);
    let report = device.snapshot().unwrap();
    assert_eq!(report.recording, "idle");
    assert_eq!(report.recording_seconds, None);
    assert_eq!(report.count, None);
    assert_eq!(report.battery_percent, Some(100));
    assert_eq!(report.storage_total_bytes, None);
    assert_eq!(report.quality, None);
    assert_eq!(report.auto_record, None);
    assert_eq!(device.transport.writes.len(), 5);
    assert_eq!(device.transport.writes[4], frame(0x0010, 5, &[], 0));
    assert!(matches!(device.info(), Err(Error::ReopenRequired)));
}

#[test]
fn sets_normal_quality_on_firmware_1_4_7_and_reads_it_back() {
    let mut device = Mock::replying([
        frame(1, 1, b"\0\x01\x04\x07serial\0", 0),
        frame(0x001f, 2, &1_u32.to_be_bytes(), 0),
        frame(0x001d, 3, &[], 0),
        frame(0x001e, 4, &[0], 0),
        frame(0x001f, 5, &0_u32.to_be_bytes(), 0),
    ]);
    device
        .set_setting(DeviceChange::Quality(RecordingQuality::Normal))
        .unwrap();
    assert_eq!(
        device.transport.writes,
        [
            frame(1, 1, &[], 0),
            frame(0x001f, 2, &[], 0),
            frame(0x001d, 3, &[], 0),
            frame(0x001e, 4, &0_u32.to_be_bytes(), 0),
            frame(0x001f, 5, &[], 0),
        ]
    );
}

#[test]
fn setting_writes_target_only_the_confirmed_switch() {
    let words = |flags: &[u32]| {
        flags
            .iter()
            .flat_map(|flag| flag.to_be_bytes())
            .collect::<Vec<_>>()
    };
    for (change, confirmed, expected_payload) in [
        (DeviceChange::AutoRecord(false), vec![2, 2, 2], vec![2]),
        (
            DeviceChange::Notification(true),
            vec![1, 2, 1],
            vec![0, 0, 1],
        ),
    ] {
        let mut device = Mock::replying([
            frame(1, 1, b"\0\x01\x04\x07serial\0", 0),
            frame(0x000b, 2, &words(&[1, 2, 2]), 0),
            frame(0x001d, 3, &[], 0),
            frame(0x000c, 4, &[0], 0),
            frame(0x000b, 5, &words(&confirmed), 0),
        ]);
        device.set_setting(change).unwrap();
        assert_eq!(
            device.transport.writes,
            [
                frame(1, 1, &[], 0),
                frame(0x000b, 2, &[], 0),
                frame(0x001d, 3, &[], 0),
                frame(0x000c, 4, &words(&expected_payload), 0),
                frame(0x000b, 5, &[], 0),
            ]
        );
    }
}

#[test]
fn refuses_mutation_when_firmware_or_setting_is_unverified() {
    let mut unsupported = Mock::replying([frame(1, 1, b"\0\x01\x04\x06serial\0", 0)]);
    assert!(matches!(
        unsupported.set_setting(DeviceChange::Quality(RecordingQuality::High)),
        Err(Error::UnsupportedSettingsFirmware)
    ));
    assert_eq!(unsupported.transport.writes, [frame(1, 1, &[], 0)]);

    let mut missing = Mock::replying([
        frame(1, 1, b"\0\x01\x04\x07serial\0", 0),
        frame(0x000b, 2, &[0, 0, 0, 1, 0, 0, 0, 2], 0),
    ]);
    assert!(matches!(
        missing.set_setting(DeviceChange::Notification(true)),
        Err(Error::SettingUnavailable)
    ));
    assert_eq!(
        missing.transport.writes,
        [frame(1, 1, &[], 0), frame(0x000b, 2, &[], 0)]
    );
}

#[test]
fn refuses_mutation_while_recording_and_skips_unchanged_settings() {
    let mut active_recording = vec![0, NAME.len() as u8];
    active_recording.extend(NAME.as_bytes());
    active_recording.extend([0, 5, 0]);
    let queries = [
        frame(1, 1, &[], 0),
        frame(0x001f, 2, &[], 0),
        frame(0x001d, 3, &[], 0),
    ];
    let mut active = Mock::replying([
        frame(1, 1, b"\0\x01\x04\x07serial\0", 0),
        frame(0x001f, 2, &0_u32.to_be_bytes(), 0),
        frame(0x001d, 3, &active_recording, 0),
    ]);
    assert!(matches!(
        active.set_setting(DeviceChange::Quality(RecordingQuality::High)),
        Err(Error::SettingWhileRecording)
    ));
    assert_eq!(active.transport.writes, queries);

    let mut unchanged = Mock::replying([
        frame(1, 1, b"\0\x01\x04\x07serial\0", 0),
        frame(0x001f, 2, &2_u32.to_be_bytes(), 0),
        frame(0x001d, 3, &[], 0),
    ]);
    unchanged
        .set_setting(DeviceChange::Quality(RecordingQuality::Normal))
        .unwrap();
    assert_eq!(unchanged.transport.writes, queries);
}

#[test]
fn writes_are_never_retried_after_timeout_rejection_or_readback_mismatch() {
    for variant in 0..3 {
        let mut replies = vec![
            frame(1, 1, b"\0\x01\x04\x07serial\0", 0),
            frame(0x001f, 2, &0_u32.to_be_bytes(), 0),
            frame(0x001d, 3, &[], 0),
        ];
        if variant > 0 {
            replies.push(frame(0x001e, 4, &[if variant == 1 { 4 } else { 0 }], 0));
        }
        if variant == 2 {
            replies.push(frame(0x001f, 5, &0_u32.to_be_bytes(), 0));
        }
        let mut device = Mock::replying(replies);
        let result = device.set_setting(DeviceChange::Quality(RecordingQuality::High));
        assert!(match variant {
            0 =>
                matches!(result, Err(Error::UnconfirmedSettingChange(cause)) if matches!(*cause, Error::Timeout)),
            1 => matches!(result, Err(Error::SettingRejected(4))),
            _ => matches!(result, Err(Error::SettingReadbackMismatch)),
        });
        assert_eq!(
            device.transport.writes.len(),
            if variant == 2 { 5 } else { 4 }
        );
        assert_eq!(
            device.transport.writes[3],
            frame(0x001e, 4, &1_u32.to_be_bytes(), 0)
        );
    }
}

#[test]
fn catalog_accepts_prefixed_count_and_spans_frames_and_usb_reads() {
    let expected = recording(17);
    let mut catalog = vec![0xff, 0xff, 0, 0, 0, 1];
    catalog.extend(entry(&expected));
    let mut wire = frame(6, 1, &2u32.to_be_bytes(), 0);
    wire.extend(frame(4, 2, &catalog[..1], 1));
    wire.extend(frame(4, 2, &catalog[1..18], 2));
    wire.extend(frame(4, 2, &catalog[18..], 0));
    let mut device = Mock::replying(wire.chunks(7).map(<[u8]>::to_vec));
    assert_eq!(device.list().unwrap(), vec![expected]);
}

#[test]
fn legacy_catalog_uses_count_and_rejects_duplicate_names() {
    let expected = recording(17);
    let bytes = entry(&expected);
    let mut valid = Mock::replying([frame(6, 1, &1u32.to_be_bytes(), 0), frame(4, 2, &bytes, 0)]);
    assert_eq!(valid.list().unwrap(), vec![expected]);

    let mut repeated = bytes.clone();
    repeated.extend(bytes);
    let mut invalid = Mock::replying([
        frame(6, 1, &2u32.to_be_bytes(), 0),
        frame(4, 2, &repeated, 0),
    ]);
    assert!(matches!(
        invalid.list(),
        Err(Error::Protocol("duplicate catalog filename"))
    ));
}

#[test]
fn transfer_copies_original_bytes_across_frames_without_magic_scanning() {
    let mut device = Mock::replying([
        frame(0x1d, 1, &[], 0),
        frame(5, 2, b"\x12\x34\0", 3),
        frame(5, 2, b"audio", 2),
    ]);
    let mut sink = Vec::new();
    device.download(&recording(8), &mut sink).unwrap();
    assert_eq!(&sink, b"\x12\x34\0audio");
    assert_eq!(
        device.transport.writes,
        [frame(0x1d, 1, &[], 0), frame(5, 2, NAME.as_bytes(), 0)]
    );
}

#[test]
fn active_recording_and_malformed_status_prevent_transfer() {
    let mut status = vec![42, NAME.len() as u8];
    status.extend(NAME.as_bytes());
    status.extend([0, 10, 1, 7]);
    let mut active = Mock::replying([frame(0x1d, 1, &status, 2)]);
    assert!(matches!(
        active.download(&recording(10), io::sink()),
        Err(Error::RecordingActive)
    ));
    assert_eq!(active.transport.writes.len(), 1);

    let mut malformed = Mock::replying([frame(0x1d, 1, &[0, 0, 0, 0, 0], 0)]);
    assert!(malformed.download(&recording(10), io::sink()).is_err());
    assert_eq!(malformed.transport.writes.len(), 1);
}

#[test]
fn short_or_oversized_transfer_invalidates_session() {
    for unexpected in [&b""[..], &b"too long"[..]] {
        let mut device = Mock::replying([
            frame(0x1d, 1, &[], 0),
            frame(5, 2, b"a", 0),
            frame(5, 2, unexpected, 0),
        ]);
        let mut saved = Vec::new();
        assert!(matches!(
            device.download(&recording(2), &mut saved),
            Err(Error::Protocol(_))
        ));
        assert_eq!(&saved, b"a");
        assert!(matches!(device.info(), Err(Error::ReopenRequired)));
    }
}

#[test]
fn timed_out_or_oversized_frame_invalidates_session() {
    let mut oversized = frame(1, 1, &[], 0);
    oversized[9] = 0x11;
    let mut device = Mock::replying([oversized]);
    assert!(matches!(
        device.info(),
        Err(Error::Protocol("frame exceeds size limit"))
    ));
    assert!(matches!(device.info(), Err(Error::ReopenRequired)));

    let mut device = Mock::replying([frame(1, 321, b"unrelated", 0)]);
    assert!(matches!(device.info(), Err(Error::Timeout)));
    assert!(matches!(device.info(), Err(Error::ReopenRequired)));
}

#[test]
fn unsafe_catalog_name_is_rejected_even_if_the_entry_is_well_formed() {
    let mut expected = recording(17);
    expected.name = "../other.hda".into();
    let mut device = Mock::replying([
        frame(6, 1, &1u32.to_be_bytes(), 0),
        frame(4, 2, &entry(&expected), 0),
    ]);
    assert!(matches!(device.list(), Err(Error::InvalidName)));
}
