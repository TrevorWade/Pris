pub mod editor;
pub mod exporter;
pub mod inspector;
pub mod mp4_writer;
pub mod thumbnail;

pub use editor::{extract_audio_track_m4a, trim_and_mix_mp4, TrackGainEdit, TrimEditOptions};
pub use exporter::{export_from_buffer, AsyncClipExporter, ExportJob, RingBufferClipExporter};
pub use inspector::{inspect_mp4, inspect_mp4_bytes, AudioTrackInfo, Mp4Inspection, VideoTrackInfo};
pub use mp4_writer::{build_mp4_bytes, write_mp4, WriteSummary};
pub use thumbnail::{generate_storyboard_jpeg, generate_thumbnail_jpeg};

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::buffer::{MemoryRingBuffer, MmapRingBuffer, PacketRingBuffer};
    use crate::encode::{AudioCodec, SyntheticMediaEncoder};
    use crate::{ClipExporter, ClipWindow};

    fn populate_buffer(buf: &mut impl PacketRingBuffer, duration_ms: u64) {
        let mut enc = SyntheticMediaEncoder::new(1280, 720, 30, 30);
        buf.set_video_config(
            enc.width(),
            enc.height(),
            enc.sps().to_vec(),
            enc.pps().to_vec(),
        );
        buf.register_audio_track(
            1,
            "Game Process",
            enc.sample_rate(),
            enc.channels(),
            AudioCodec::Aac,
            enc.audio_specific_config().to_vec(),
        );
        buf.register_audio_track(
            2,
            "System Loopback",
            enc.sample_rate(),
            enc.channels(),
            AudioCodec::Aac,
            enc.audio_specific_config().to_vec(),
        );
        buf.register_audio_track(
            3,
            "Microphone",
            enc.sample_rate(),
            enc.channels(),
            AudioCodec::Aac,
            enc.audio_specific_config().to_vec(),
        );
        let (video, audio) = enc.generate_sequence(duration_ms, &[1, 2, 3]);
        for v in video {
            buf.push_video(v).unwrap();
        }
        for a in audio {
            buf.push_audio(a).unwrap();
        }
    }

    #[test]
    fn synthetic_multitrack_mp4_valid_and_synced() {
        let dir = tempfile::tempdir().unwrap();
        let out_path = dir.path().join("multitrack_clip.mp4");

        let mut buf = MemoryRingBuffer::new(15_000);
        populate_buffer(&mut buf, 10_000);

        let window = ClipWindow::new(6_000, 3_000, 2_000); // 5s total [3s, 8s]
        let summary = export_from_buffer(&buf, window, None, &out_path).unwrap();
        assert_eq!(summary.audio_tracks, 3);
        assert!(summary.video_keyframes >= 5);

        let info = inspect_mp4(&out_path).unwrap();
        assert!(info.valid, "inspection errors: {:?}", info.errors);
        assert!(info.has_ftyp && info.has_moov && info.has_mdat);
        assert_eq!(info.major_brand, "isom");
        assert_eq!(info.video_tracks.len(), 1);
        assert_eq!(info.video_tracks[0].codec, "avc1");
        assert_eq!(info.video_tracks[0].width, 1280);
        assert_eq!(info.video_tracks[0].height, 720);
        assert!(info.video_tracks[0].has_avcc);
        assert_eq!(info.audio_tracks.len(), 3);
        // Default track (index 0) is placed last so Windows Media Foundation's LIFO track list selects it.
        assert_eq!(info.audio_tracks[0].handler_name, "System Loopback");
        assert_eq!(info.audio_tracks[1].handler_name, "Microphone");
        assert_eq!(info.audio_tracks[2].handler_name, "Game Process");
        for track in &info.audio_tracks {
            assert_eq!(track.codec, "mp4a");
            assert!(track.has_esds);
            assert_eq!(track.sample_rate, 48_000);
            assert_eq!(track.channels, 2);
        }
        assert!(
            (4_000..=6_100).contains(&info.duration_ms),
            "expected ~5000ms (±1 GOP), got {}ms",
            info.duration_ms
        );
        assert!(
            info.av_sync_drift_ms <= 40,
            "A/V sync drift {}ms exceeded 40ms threshold",
            info.av_sync_drift_ms
        );
    }

    #[test]
    fn async_export_from_mmap_ring_buffer() {
        let dir = tempfile::tempdir().unwrap();
        let ring_path = dir.path().join("mmap_buf.bin");
        let out_path = dir.path().join("async_clip.mp4");

        let mut buf = MmapRingBuffer::with_path(&ring_path, 10_000, 128 * 1024).unwrap();
        populate_buffer(&mut buf, 6_000);

        let shared = Arc::new(Mutex::new(buf));
        let exporter = RingBufferClipExporter::new(Arc::clone(&shared));
        let window = ClipWindow::new(4_000, 2_000, 1_000);
        exporter
            .export(window, out_path.to_str().unwrap())
            .unwrap();

        let info = inspect_mp4(&out_path).unwrap();
        assert!(info.valid, "errors: {:?}", info.errors);
        assert_eq!(info.audio_tracks.len(), 3);
        assert!(info.av_sync_drift_ms <= 40);
    }

    #[test]
    fn inspector_rejects_corrupt_mp4() {
        let info = inspect_mp4_bytes(b"not a valid mp4 file").unwrap();
        assert!(!info.valid);
        assert!(!info.errors.is_empty());
    }
}

