use std::io::Write;
fn main() {
    if std::env::args().nth(1).as_deref() == Some("http://127.0.0.1:17891/login/flow/1") {
        let mut s = std::net::TcpStream::connect("127.0.0.1:17891").unwrap();
        s.write_all(b"GET /login/flow/1 HTTP/1.0\r\nHost: 127.0.0.1:17891\r\n\r\n")
            .unwrap();
        std::io::copy(&mut s, &mut std::io::sink()).unwrap();
    }
}
