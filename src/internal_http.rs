//! HTTP transport for requests authenticated with the companion API's shared key.
use reqwest::{blocking::ClientBuilder, redirect::Policy};

pub(crate) fn client_builder() -> ClientBuilder {
    ClientBuilder::new().redirect(Policy::none())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, ErrorKind, Write},
        net::TcpListener,
        thread,
        time::Duration,
    };

    #[test]
    fn internal_credentials_stay_at_the_configured_endpoint() {
        for (method, status) in [("GET", 302), ("POST", 307), ("POST", 308)] {
            let origin = TcpListener::bind("127.0.0.1:0").unwrap();
            let target = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/internal", origin.local_addr().unwrap());
            let location = format!("http://{}/redirected", target.local_addr().unwrap());
            let server = thread::spawn(move || {
                let (mut stream, _) = origin.accept().unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                let mut reader = BufReader::new(&stream);
                let mut header = String::new();
                loop {
                    assert!(reader.read_line(&mut header).unwrap() > 0);
                    if header.ends_with("\r\n\r\n") { break; }
                }
                assert!(header.to_ascii_lowercase().contains("x-rustdesk-internal-key: test-key\r\n"));
                write!(stream, "HTTP/1.1 {status} Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            });
            let client = client_builder().no_proxy().timeout(Duration::from_secs(3)).build().unwrap();
            let request = if method == "POST" { client.post(&url).body("test-session-token") } else { client.get(&url) };
            let response = request.header("X-RustDesk-Internal-Key", "test-key").send().unwrap();
            assert_eq!(response.status().as_u16(), status);
            server.join().unwrap();
            target.set_nonblocking(true).unwrap();
            assert_eq!(target.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
        }
    }
}
