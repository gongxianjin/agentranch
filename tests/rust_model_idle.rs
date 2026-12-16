//! Exercise the HTTP-body idle gate through real loopback TCP and the SSE decoder.
use agentranch::core::{live_output::LiveOutput, model_request, model_stream::read_chat_stream};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const DELTA: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"part\"}}]}\n\n";
const END: &str = "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

fn exchange(
    total: Duration,
    idle: Duration,
    reply: impl FnOnce(&mut TcpStream, mpsc::Receiver<()>) + Send + 'static,
    verify: impl FnOnce(model_request::DeadlineStream<model_request::ChatResponse>),
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1/chat/completions", listener.local_addr().unwrap());
    let (stop, stopped) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
        stream.set_nodelay(true).unwrap();
        let mut input = BufReader::new(&stream);
        let mut lines = (&mut input).lines().map(Result::unwrap);
        assert_eq!(lines.next().unwrap(), "POST /v1/chat/completions HTTP/1.1");
        let mut length = None;
        for header in lines.take_while(|line| !line.is_empty()) {
            if let Some(size) = header.to_lowercase().strip_prefix("content-length:") {
                length = Some(size.trim().parse::<usize>().unwrap());
            }
        }
        input.read_exact(&mut vec![0; length.unwrap()]).unwrap();
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{DELTA}").unwrap();
        reply(&mut stream, stopped);
        listener.set_nonblocking(true).unwrap();
        assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock,
            "a timeout must not create a second POST");
    });
    let client = reqwest::blocking::Client::builder().no_proxy().build().unwrap();
    let response = model_request::send_chat_request_with_timeouts(
        &client, &url, "synthetic-token", &serde_json::json!({"stream":true}),
        total, Duration::from_secs(1), idle,
    ).unwrap();
    assert_eq!(response.status(), 200);
    verify(response);
    let _ = stop.send(());
    server.join().unwrap();
}

#[test]
fn silent_body_after_one_delta_reports_idle_not_total_or_first_byte() {
    exchange(Duration::from_secs(3), Duration::from_millis(200), |_, stopped| {
        let _ = stopped.recv_timeout(Duration::from_millis(1600));
    }, |stream| {
        let started = Instant::now();
        let mut partial = String::new();
        let err = read_chat_stream(stream, &mut |event| {
            if let LiveOutput::Delta(text) = event { partial.push_str(&text); }
        }).err().expect("a silent stream must fail");
        assert_eq!(partial, "part");
        let detail = format!("{err:#}");
        assert!(detail.contains("model stream idle timeout"), "{detail}");
        assert!(!detail.contains("first byte") && !detail.contains("total deadline"));
        assert!(started.elapsed() < Duration::from_secs(1), "idle gate waited for total budget");
    });
}

#[test]
fn new_body_bytes_reset_idle_even_inside_an_incomplete_sse_event() {
    exchange(Duration::from_secs(3), Duration::from_millis(350), |stream, _| {
        for piece in DELTA.as_bytes().chunks(10) {
            std::thread::sleep(Duration::from_millis(105));
            stream.write_all(piece).unwrap();
        }
        stream.write_all(END.as_bytes()).unwrap();
    }, |stream| {
        let chat = read_chat_stream(stream, &mut |_| {}).unwrap();
        assert_eq!(chat.content, "partpart");
    });
}

#[test]
fn stalled_read_is_timed_out_and_cannot_resume_on_late_bytes() {
    exchange(Duration::from_secs(3), Duration::from_millis(180), |stream, _| {
        std::thread::sleep(Duration::from_millis(450));
        let _ = stream.write_all(END.as_bytes());
    }, |mut stream| {
        let mut first = vec![0; DELTA.len()];
        stream.read_exact(&mut first).unwrap();
        assert_eq!(first, DELTA.as_bytes());
        let err = stream.read(&mut [0u8; 4]).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(err.to_string().contains("model stream idle timeout"));
        assert!(!matches!(stream.read(&mut [0u8; 4]), Ok(1..)));
    });
}

#[test]
fn smaller_total_budget_wins_over_idle() {
    exchange(Duration::from_millis(450), Duration::from_secs(2), |_, stopped| {
        let _ = stopped.recv_timeout(Duration::from_secs(2));
    }, |mut stream| {
        let mut body = Vec::new();
        let err = stream.read_to_end(&mut body).unwrap_err();
        assert_eq!(body, DELTA.as_bytes());
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(err.to_string().contains("total deadline"), "{err}");
    });
}
