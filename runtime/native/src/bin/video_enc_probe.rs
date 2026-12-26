//! Standalone Native D3D12 Video Encoder (2560x1440 H.264) Hardware Probe & End-to-End Verification.
//!
//! Runs with D3D12 Debug Layer ON (0 errors required), encodes 90 synthetic 2560x1440 RGBA frames
//! (with a 1-frame bright magenta flicker flash on frame #45), muxes to VFR MP4, and reports
//! hardware encode timing, compressed bitrate, VRAM/RAM footprint, and D3D12 error count.

use doomsday_native::adapter::create_adapter_and_device;
use doomsday_native::d3d12_video::{
    D3d12H264Encoder, DEFAULT_GOP_LEN, DEFAULT_QP_I, DEFAULT_QP_P, EncodedVideoPacket,
    VIDEO_RING_SLOTS, write_vfr_h264_mp4,
};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::Instant;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC, D3D12_COMMAND_QUEUE_FLAG_NONE,
    D3D12_COMMAND_QUEUE_PRIORITY_NORMAL, D3D12_FENCE_FLAG_NONE, D3D12_HEAP_FLAG_NONE,
    D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_UPLOAD, D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    D3D12_RESOURCE_BARRIER, D3D12_RESOURCE_BARRIER_0, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
    D3D12_RESOURCE_BARRIER_FLAG_NONE, D3D12_RESOURCE_BARRIER_TYPE_TRANSITION, D3D12_RESOURCE_DESC,
    D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COMMON,
    D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_GENERIC_READ,
    D3D12_RESOURCE_TRANSITION_BARRIER, D3D12_TEXTURE_COPY_LOCATION, D3D12_TEXTURE_COPY_LOCATION_0,
    D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
    D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ID3D12CommandAllocator, ID3D12CommandList, ID3D12CommandQueue,
    ID3D12Fence, ID3D12GraphicsCommandList, ID3D12InfoQueue, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows_core::Interface;
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Threading::WaitForSingleObject;

unsafe extern "system" {
    fn CreateEventW(
        lp_event_attributes: *const std::ffi::c_void,
        b_manual_reset: i32,
        b_initial_state: i32,
        lp_name: *const u16,
    ) -> *mut std::ffi::c_void;
}

fn main() {
    let out_mp4 = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"build\runs\r20\probe_1440p.mp4"));
    if let Some(p) = out_mp4.parent() {
        let _ = std::fs::create_dir_all(p);
    }

    let created = create_adapter_and_device(false, true, false).expect("HW D3D12 device");
    let dev = &created.device;
    let iq = dev.cast::<ID3D12InfoQueue>().ok();
    if let Some(ref q) = iq {
        unsafe { q.ClearStoredMessages() };
    }

    let w = 2560u32;
    let h = 1440u32;
    let mut enc = D3d12H264Encoder::new(dev, w, h, DEFAULT_QP_I, DEFAULT_QP_P, DEFAULT_GOP_LEN)
        .expect("D3d12H264Encoder::new");
    println!(
        "D3D12_VIDEO_PROBE OK: adapter='{}' {}x{} H.264 Main level={} cabac={} deblock={} dpb_array={} vram={:.1}MiB rb_ram={:.1}MiB",
        created.caps.name,
        w,
        h,
        enc.level.0,
        enc.cabac,
        enc.deblocking_mode_id(),
        enc.dpb_is_array,
        enc.vram_bytes as f64 / (1024.0 * 1024.0),
        enc.readback_ram_bytes as f64 / (1024.0 * 1024.0),
    );

    // Direct queue to upload synthetic animated RGBA frames (simulating SwapChain backbuffer copy)
    let dq: ID3D12CommandQueue = unsafe {
        dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
            Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
            Priority: D3D12_COMMAND_QUEUE_PRIORITY_NORMAL.0,
            Flags: D3D12_COMMAND_QUEUE_FLAG_NONE,
            NodeMask: 0,
        })
        .unwrap()
    };
    let d_alloc: ID3D12CommandAllocator =
        unsafe { dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap() };
    let d_list: ID3D12GraphicsCommandList = unsafe {
        let cl: ID3D12GraphicsCommandList = dev
            .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &d_alloc, None)
            .unwrap();
        cl.Close().unwrap();
        cl
    };
    let d_fence: ID3D12Fence = unsafe { dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap() };
    let d_ev = HANDLE(unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) });

    let tdesc = unsafe { enc.rgba_inputs[0].GetDesc() };
    let mut fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
    let mut up_bytes = 0u64;
    unsafe {
        dev.GetCopyableFootprints(&tdesc, 0, 1, 0, Some(&mut fp), None, None, Some(&mut up_bytes));
    }
    let up_buf: ID3D12Resource = unsafe {
        let mut r: Option<ID3D12Resource> = None;
        dev.CreateCommittedResource(
            &D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_UPLOAD,
                ..Default::default()
            },
            D3D12_HEAP_FLAG_NONE,
            &D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: up_bytes,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_UNKNOWN,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: D3D12_RESOURCE_FLAG_NONE,
                ..Default::default()
            },
            D3D12_RESOURCE_STATE_GENERIC_READ,
            None,
            &mut r,
        )
        .unwrap();
        r.unwrap()
    };

    // Pre-fill a detailed static gradient background once in upload buffer
    let mut up_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
    unsafe { up_buf.Map(0, None, Some(&mut up_ptr)).unwrap() };
    let pitch = fp.Footprint.RowPitch as usize;
    let base = up_ptr as *mut u8;
    for y in 0..h as usize {
        for x in 0..w as usize {
            let p = unsafe { base.add(y * pitch + x * 4) };
            unsafe {
                *p = ((x * 255) / w as usize) as u8;
                *p.add(1) = ((y * 255) / h as usize) as u8;
                *p.add(2) = (((x ^ y) >> 3) & 0xFF) as u8;
                *p.add(3) = 255;
            }
        }
    }

    let n_frames = 90u64;
    let mut pending = VecDeque::new();
    let mut packets: Vec<EncodedVideoPacket> = Vec::with_capacity(n_frames as usize);
    let t0 = Instant::now();
    let mut d_fv = 0u64;
    let qpc_freq = 10_000_000.0f64;

    for i in 0..n_frames {
        // Drain oldest slot before reusing its ring slot
        if pending.len() >= VIDEO_RING_SLOTS {
            let old = pending.pop_front().unwrap();
            packets.push(enc.collect_encoded(&old).expect("collect_encoded"));
        }
        let slot = (i as usize) % VIDEO_RING_SLOTS;

        // Wait previous upload on d_fence before rewriting upload buffer
        unsafe {
            if d_fence.GetCompletedValue() < d_fv {
                d_fence.SetEventOnCompletion(d_fv, d_ev).unwrap();
                WaitForSingleObject(d_ev.0, 5000);
            }
        }
        // Paint a moving white bar + a 1-frame bright magenta flicker box (256x256) ONLY on frame #45!
        let flash = i == 45;
        for y in 400..656usize {
            let row = unsafe { base.add(y * pitch) };
            for x in 1000..1256usize {
                let p = unsafe { row.add(x * 4) };
                unsafe {
                    if flash {
                        *p = 255;
                        *p.add(1) = 20;
                        *p.add(2) = 240;
                    } else {
                        *p = ((x * 255) / w as usize) as u8;
                        *p.add(1) = ((y * 255) / h as usize) as u8;
                        *p.add(2) = (((x ^ y) >> 3) & 0xFF) as u8;
                    }
                }
            }
        }
        // Upload -> rgba_inputs[slot]
        unsafe {
            d_alloc.Reset().unwrap();
            d_list.Reset(&d_alloc, None).unwrap();
            let b0 = D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                        pResource: std::mem::ManuallyDrop::new(Some(enc.rgba_inputs[slot].clone())),
                        Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                        StateBefore: D3D12_RESOURCE_STATE_COMMON,
                        StateAfter: D3D12_RESOURCE_STATE_COPY_DEST,
                    }),
                },
            };
            d_list.ResourceBarrier(&[b0]);
            let dst_loc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(enc.rgba_inputs[slot].clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            let src_loc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(up_buf.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: fp },
            };
            d_list.CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, None);
            let b1 = D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                        pResource: std::mem::ManuallyDrop::new(Some(enc.rgba_inputs[slot].clone())),
                        Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                        StateBefore: D3D12_RESOURCE_STATE_COPY_DEST,
                        StateAfter: D3D12_RESOURCE_STATE_COMMON,
                    }),
                },
            };
            d_list.ResourceBarrier(&[b1]);
            d_list.Close().unwrap();
            let cl: ID3D12CommandList = d_list.cast().unwrap();
            dq.ExecuteCommandLists(&[Some(cl)]);
            d_fv += 1;
            dq.Signal(&d_fence, d_fv).unwrap();
        }

        // Variable frame duration: alternating 9ms / 11ms (~100 fps VFR)
        let dt_ms = if i % 2 == 0 { 9.0 } else { 11.0 };
        let qpc = 1_000_000 + i * 100_000 + if i % 2 == 1 { 10_000 } else { 0 };
        let p = enc
            .submit_slot(slot, Some((&d_fence, d_fv)), 1000 + i, 1 + i, qpc, i as f64 * 0.01, i as f64 * 0.01, dt_ms)
            .expect("submit_slot");
        pending.push_back(p);
    }
    while let Some(old) = pending.pop_front() {
        packets.push(enc.collect_encoded(&old).expect("collect_encoded drain"));
    }
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let total_bytes: usize = packets.iter().map(|p| p.annexb_vcl.len()).sum();
    let mp4_bytes = write_vfr_h264_mp4(
        &out_mp4,
        w,
        h,
        &enc.sps_nal,
        &enc.pps_nal,
        &packets,
        qpc_freq,
    )
    .expect("write_vfr_h264_mp4");

    let mut d3d_msgs = 0u64;
    if let Some(ref q) = iq {
        unsafe {
            d3d_msgs = q.GetNumStoredMessages();
            for m_i in 0..d3d_msgs.min(20) {
                let mut len = 0usize;
                let _ = q.GetMessage(m_i, None, &mut len);
                if len > 0 {
                    let mut buf = vec![0u8; len];
                    if q.GetMessage(m_i, Some(buf.as_mut_ptr().cast()), &mut len).is_ok() {
                        let msg = &*(buf.as_ptr() as *const windows::Win32::Graphics::Direct3D12::D3D12_MESSAGE);
                        let txt = std::ffi::CStr::from_ptr(msg.pDescription.cast()).to_string_lossy();
                        println!("D3D12 MSG #{m_i} [id={} sev={}]: {txt}", msg.ID.0, msg.Severity.0);
                    }
                }
            }
        }
    }
    println!(
        "ENCODE_DONE: frames={} total={:.1}ms ({:.2}ms/f = {:.1}fps) raw_h264={:.2}MiB ({:.1}KB/f) mp4={}B d3d12_msgs={} out={}",
        packets.len(),
        elapsed_ms,
        elapsed_ms / packets.len() as f64,
        packets.len() as f64 * 1000.0 / elapsed_ms,
        total_bytes as f64 / (1024.0 * 1024.0),
        total_bytes as f64 / (packets.len() as f64 * 1024.0),
        mp4_bytes,
        d3d_msgs,
        out_mp4.display(),
    );
    unsafe {
        up_buf.Unmap(0, None);
        let _ = CloseHandle(d_ev.0);
    }
    assert_eq!(d3d_msgs, 0, "Expected 0 D3D12 debug messages!");
}
