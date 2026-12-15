use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, RwLock,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{anyhow, Result};
use ndarray::{s, Array, ArrayView2, Axis};
use opencv::{
    core::{AlgorithmHint, Point, Rect, Scalar, Size, Vector},
    highgui,
    imgproc,
    prelude::*,
    videoio,
};
use ort::{inputs, session::Session, value::TensorRef};

// Standard 80 COCO classes
const COCO_CLASSES: [&str; 80] = [
    "person", "bicycle", "car", "motorcycle", "airplane", "bus", "train", "truck", "boat",
    "traffic light", "fire hydrant", "stop sign", "parking meter", "bench", "bird", "cat", "dog",
    "horse", "sheep", "cow", "elephant", "bear", "zebra", "giraffe", "backpack", "umbrella",
    "handbag", "tie", "suitcase", "frisbee", "skis", "snowboard", "sports ball", "kite",
    "baseball bat", "baseball glove", "skateboard", "surfboard", "tennis racket", "bottle",
    "wine glass", "cup", "fork", "knife", "spoon", "bowl", "banana", "apple", "sandwich",
    "orange", "broccoli", "carrot", "hot dog", "pizza", "donut", "cake", "chair", "couch",
    "potted plant", "bed", "dining table", "toilet", "tv", "laptop", "mouse", "remote",
    "keyboard", "cell phone", "microwave", "oven", "toaster", "sink", "refrigerator", "book",
    "clock", "vase", "scissors", "teddy bear", "hair drier", "toothbrush",
];

#[derive(Clone)]
struct Detection {
    bbox: Rect,
    label: String,
}

fn main() -> Result<()> {
    // 1. Initialize ONNX Runtime environment & session
    let env = ort::init()
        .with_name("yolo_cam")
        .build()
        .map_err(|e| anyhow!("{e}"))?;

    let mut session = Session::builder(&env)
        .map_err(|e| anyhow!("{e}"))?
        .with_intra_threads(2) // Keep thread count modest to preserve system responsiveness
        .map_err(|e| anyhow!("{e}"))?
        .commit_from_file("yolov8n.onnx")
        .map_err(|e| anyhow!("{e}"))?;

    // 2. Open webcam with V4L2 directly (avoids GStreamer negotiation errors on Linux)
    let mut cam = videoio::VideoCapture::new(0, videoio::CAP_V4L2)?;
    if !videoio::VideoCapture::is_opened(&cam)? {
        anyhow::bail!("Unable to open default camera!");
    }

    // Request MJPG so USB bandwidth supports 60 FPS cleanly
    let mjpg = videoio::VideoWriter::fourcc('M', 'J', 'P', 'G')? as f64;
    let _ = cam.set(videoio::CAP_PROP_FOURCC, mjpg);
    let _ = cam.set(videoio::CAP_PROP_FRAME_WIDTH, 1280.0);
    let _ = cam.set(videoio::CAP_PROP_FRAME_HEIGHT, 720.0);
    let _ = cam.set(videoio::CAP_PROP_FPS, 60.0);
    let _ = cam.set(videoio::CAP_PROP_BUFFERSIZE, 1.0); // Minimize camera driver buffer lag

    // 3. Shared state between UI thread (60 FPS) and Inference thread (15 FPS)
    let latest_frame: Arc<Mutex<Option<Mat>>> = Arc::new(Mutex::new(None));
    let detections: Arc<RwLock<Vec<Detection>>> = Arc::new(RwLock::new(Vec::new()));
    let running = Arc::new(AtomicBool::new(true));

    let worker_frame = Arc::clone(&latest_frame);
    let worker_detections = Arc::clone(&detections);
    let worker_running = Arc::clone(&running);

    // 4. Spawn non-blocking 15 FPS inference worker
    let inference_handle = thread::spawn(move || -> Result<()> {
        let input_size = 640;
        let target_interval = Duration::from_micros(1_000_000 / 15); // ~66.6ms (15 FPS)
        let mut input_tensor = Array::<f32, _>::zeros((1, 3, input_size as usize, input_size as usize));
        let mut resized = Mat::default();
        let mut rgb = Mat::default();

        while worker_running.load(Ordering::Relaxed) {
            let loop_start = Instant::now();

            // Grab the latest frame (overwriting older unread frames)
            let frame_opt = {
                let mut guard = worker_frame.lock().unwrap();
                guard.take()
            };

            if let Some(frame) = frame_opt {
                let orig_width = frame.cols() as f32;
                let orig_height = frame.rows() as f32;

                // Preprocess: Resize -> RGB -> Normalized CHW tensor
                imgproc::resize(
                    &frame,
                    &mut resized,
                    Size::new(input_size, input_size),
                    0.0,
                    0.0,
                    imgproc::INTER_LINEAR,
                )?;

                imgproc::cvt_color(
                    &resized,
                    &mut rgb,
                    imgproc::COLOR_BGR2RGB,
                    0,
                    AlgorithmHint::ALGO_HINT_DEFAULT,
                )?;

                // Fast slice copy instead of per-pixel bounds-checked indexing
                let rgb_bytes = rgb.data_bytes()?;
                let plane_size = (input_size * input_size) as usize;
                let tensor_slice = input_tensor.as_slice_mut().unwrap();
                for i in 0..plane_size {
                    let base = i * 3;
                    tensor_slice[i] = rgb_bytes[base] as f32 * (1.0 / 255.0);
                    tensor_slice[plane_size + i] = rgb_bytes[base + 1] as f32 * (1.0 / 255.0);
                    tensor_slice[2 * plane_size + i] = rgb_bytes[base + 2] as f32 * (1.0 / 255.0);
                }

                // Run inference
                let tensor_ref =
                    TensorRef::from_array_view(&input_tensor).map_err(|e| anyhow!("{e}"))?;
                let outputs = session
                    .run(inputs!["images" => tensor_ref])
                    .map_err(|e| anyhow!("{e}"))?;

                let (shape, data) = outputs["output0"]
                    .try_extract_tensor::<f32>()
                    .map_err(|e| anyhow!("{e}"))?;

                let rows = shape[1] as usize;
                let cols = shape[2] as usize;
                let predictions = ArrayView2::from_shape((rows, cols), data)?.reversed_axes();

                let mut raw_boxes = Vector::<Rect>::new();
                let mut confidences = Vector::<f32>::new();
                let mut class_ids = Vec::<usize>::new();

                let x_scale = orig_width / input_size as f32;
                let y_scale = orig_height / input_size as f32;

                for row in predictions.axis_iter(Axis(0)) {
                    let class_scores = row.slice(s![4..]);
                    let (class_id, &max_score) = class_scores
                        .iter()
                        .enumerate()
                        .max_by(|a, b| a.1.partial_cmp(b.1).unwrap())
                        .unwrap();

                    if max_score > 0.45 {
                        let cx = row[0] * x_scale;
                        let cy = row[1] * y_scale;
                        let w = row[2] * x_scale;
                        let h = row[3] * y_scale;

                        raw_boxes.push(Rect::new(
                            (cx - w / 2.0) as i32,
                            (cy - h / 2.0) as i32,
                            w as i32,
                            h as i32,
                        ));
                        confidences.push(max_score);
                        class_ids.push(class_id);
                    }
                }

                let mut indices = Vector::<i32>::new();
                opencv::dnn::nms_boxes(&raw_boxes, &confidences, 0.45, 0.5, &mut indices, 1.0, 0)?;

                let mut new_detections = Vec::with_capacity(indices.len());
                for idx in indices {
                    let i = idx as usize;
                    let bbox = raw_boxes.get(i)?;
                    let conf = confidences.get(i)?;
                    new_detections.push(Detection {
                        bbox,
                        label: format!("{} ({:.0}%)", COCO_CLASSES[class_ids[i]], conf * 100.0),
                    });
                }

                // Swap in the fresh detections
                if let Ok(mut det_guard) = worker_detections.write() {
                    *det_guard = new_detections;
                }
            }

            // Pace worker to 15 FPS so it sleeps instead of pegging a CPU core
            let elapsed = loop_start.elapsed();
            if elapsed < target_interval {
                thread::sleep(target_interval - elapsed);
            }
        }

        Ok(())
    });

    // 5. Main UI Loop (60 FPS)
    let window = "Rust YOLOv8 Object Detection";
    highgui::named_window(window, highgui::WINDOW_NORMAL | highgui::WINDOW_KEEPRATIO)?;

    let mut frame = Mat::default();
    let frame_interval = Duration::from_micros(1_000_000 / 60); // ~16.6ms (60 FPS)

    println!("Starting live feed (60 FPS UI / 15 FPS AI). Press 'q' or ESC to exit.");

    loop {
        let tick = Instant::now();

        cam.read(&mut frame)?;
        if frame.empty() {
            continue;
        }

        // Hand off latest frame without blocking if worker is mid-inference
        if let Ok(mut guard) = latest_frame.try_lock() {
            *guard = Some(frame.try_clone()?);
        }

        // Read latest cached detections without blocking
        if let Ok(det_guard) = detections.try_read() {
            for det in det_guard.iter() {
                imgproc::rectangle(
                    &mut frame,
                    det.bbox,
                    Scalar::new(0.0, 255.0, 0.0, 0.0),
                    2,
                    imgproc::LINE_8,
                    0,
                )?;

                let text_pos = Point::new(det.bbox.x, (det.bbox.y - 8).max(15));
                imgproc::put_text(
                    &mut frame,
                    &det.label,
                    text_pos,
                    imgproc::FONT_HERSHEY_SIMPLEX,
                    0.6,
                    Scalar::new(0.0, 255.0, 0.0, 0.0),
                    2,
                    imgproc::LINE_8,
                    false,
                )?;
            }
        }

        highgui::imshow(window, &frame)?;

        // Wait remaining frame budget (at least 1ms for GUI event pumping)
        let elapsed = tick.elapsed();
        let wait_ms = frame_interval
            .saturating_sub(elapsed)
            .as_millis()
            .max(1) as i32;

        let key = highgui::wait_key(wait_ms)?;
        if key == 27 || key == 'q' as i32 {
            break;
        }
    }

    // Clean shutdown
    running.store(false, Ordering::Relaxed);
    let _ = inference_handle.join();

    Ok(())
}
