//! A tiny web server for tests.

use std::io::{Read, Write};
use std::net::TcpListener;

/// Serves `body` once per connection, on a random port. Whoever doesn't ask for it unchanged gets
/// something else, like from servers that compress by themselves.
pub fn serve(body: Vec<u8>, connections: usize) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming().take(connections) {
            let mut stream = stream.unwrap();
            let mut request = [0; 4096];
            let n = stream.read(&mut request).unwrap_or(0);
            let request = String::from_utf8_lossy(&request[..n]).to_lowercase();
            let unchanged = request.contains("accept-encoding: identity");
            let body: &[u8] = if unchanged { &body } else { b"compressed" };
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body);
        }
    });
    url
}
