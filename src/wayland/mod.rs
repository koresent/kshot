pub mod gui_session;
pub mod shm;

pub use gui_session::GuiSession;

use crate::capture::CaptureFrame;
use crate::cli::GuiArgs;
use crate::config::Config;
use crate::error::{KshotError, Result};
use gui_session::{composite_layout, SrcRect, View};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use wayland_client::protocol::wl_output;
use wayland_client::Connection;
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

pub fn run_gui(
    frame: CaptureFrame,
    target_output_name: Option<String>,
    config: Config,
    gui_args: GuiArgs,
) -> Result<()> {
    let conn = Connection::connect_to_env()
        .map_err(|e| KshotError::WaylandConnection(format!("Cannot connect to Wayland display: {e}")))?;

    let running = Arc::new(AtomicBool::new(true));
    let mut session = GuiSession::new(
        frame,
        target_output_name.clone(),
        config,
        gui_args,
        Arc::clone(&running),
    );

    let mut event_queue = conn.new_event_queue();
    let qh = event_queue.handle();

    let display = conn.display();
    display.get_registry(&qh, ());

    let _ = conn.flush();
    event_queue
        .roundtrip(&mut session)
        .map_err(|e| KshotError::WaylandProtocol(format!("Initial roundtrip failed: {e}")))?;

    // Logical output geometry, needed to slice a multi-monitor capture
    if let Some(manager) = &session.xdg_output_manager {
        for (i, (output, _, _)) in session.outputs.iter().enumerate() {
            manager.get_xdg_output(output, &qh, i);
        }
    }

    // Second roundtrip to ensure wl_output::name and xdg_output events are processed
    let _ = conn.flush();
    event_queue
        .roundtrip(&mut session)
        .map_err(|e| KshotError::WaylandProtocol(format!("Output name roundtrip failed: {e}")))?;

    let compositor = session
        .compositor
        .clone()
        .ok_or_else(|| KshotError::WaylandProtocol("Missing wl_compositor in Wayland registry".into()))?;

    let layer_shell = session
        .layer_shell
        .clone()
        .ok_or_else(|| KshotError::WaylandProtocol("Compositor does not support zwlr_layer_shell_v1".into()))?;

    // Without an explicit output the frame is grim's capture of the whole layout:
    // every output then shows its own part of it.
    let (frame_w, frame_h) = (session.width, session.height);
    let slices = match session.target_output_name {
        None if session.viewporter.is_some() => composite_layout(&session.output_rects, frame_w, frame_h),
        _ => None,
    };

    let targets: Vec<(Option<wl_output::WlOutput>, i32, SrcRect)> = match slices {
        Some(slices) => {
            session.composite = true;
            session
                .outputs
                .iter()
                .zip(slices)
                .map(|((out, _, scale), src)| (Some(out.clone()), *scale, src))
                .collect()
        }
        None => {
            // Find the wl_output corresponding to the target monitor name
            let matched = session
                .target_output_name
                .as_ref()
                .and_then(|target| {
                    session.outputs.iter().find(|(_, name, _)| name.as_deref() == Some(target.as_str()))
                })
                .or_else(|| session.outputs.first());
            let src = SrcRect { x: 0, y: 0, w: frame_w, h: frame_h };
            vec![(matched.map(|m| m.0.clone()), matched.map_or(1, |m| m.2), src)]
        }
    };

    for (i, (output, scale, src)) in targets.into_iter().enumerate() {
        let surface = compositor.create_surface(&qh, ());
        let viewport = session.viewporter.as_ref().map(|vp| vp.get_viewport(&surface, &qh, ()));
        if let Some(fsm) = &session.fractional_scale_manager {
            fsm.get_fractional_scale(&surface, &qh, i);
        }

        let layer_surface = layer_shell.get_layer_surface(
            &surface,
            output.as_ref(),
            zwlr_layer_shell_v1::Layer::Overlay,
            "kshot".to_string(),
            &qh,
            i,
        );

        // Using (0, 0) with all 4 anchors instructs layer-shell to size the surface
        // to fill the target output completely.
        layer_surface.set_size(0, 0);
        layer_surface.set_anchor(
            zwlr_layer_surface_v1::Anchor::Top
                | zwlr_layer_surface_v1::Anchor::Bottom
                | zwlr_layer_surface_v1::Anchor::Left
                | zwlr_layer_surface_v1::Anchor::Right,
        );
        layer_surface.set_exclusive_zone(-1);
        layer_surface.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive);

        surface.commit();

        session.views.push(View {
            surface,
            viewport,
            fractional_scale_120: None,
            output_scale: scale,
            logical_width: src.w,
            logical_height: src.h,
            src,
            configured: false,
            shm_buffers: None,
            current_buf_idx: 0,
            buf_needs_full_copy: [true, true],
            prev_cursor_rects: [None, None],
            needs_render: false,
            frame_callback_pending: false,
        });
    }
    // A preselected region was laid out before the outputs were known
    session.layout_toolbar();

    let _ = conn.flush();

    while running.load(Ordering::SeqCst) {
        if event_queue.blocking_dispatch(&mut session).is_err() {
            break;
        }
        let _ = conn.flush();
    }

    Ok(())
}
