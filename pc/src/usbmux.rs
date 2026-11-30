//! Minimal client for usbmux, Apple's USB multiplexing service.
//!
//! On Windows the service is "Apple Mobile Device Service" (installed with
//! the Apple Devices app or iTunes) and listens on `127.0.0.1:27015`. On
//! Linux and macOS it is `usbmuxd` on the Unix socket `/var/run/usbmuxd`.
//! The `USBMUXD_SOCKET_ADDRESS` environment variable overrides the address,
//! as with libimobiledevice: `host:port` for TCP or `UNIX:/path`.
//!
//! The protocol: each message is a 16-byte little-endian header
//! (`length, version = 1, type = 8 (plist), tag`) followed by an XML plist.
//! After a successful `Connect`, the same socket becomes a raw byte tunnel
//! to the requested TCP port on the device.

use std::fmt;
use std::io::{self, Cursor, Read, Write};
use std::net::TcpStream;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::time::Duration;

use plist::{Dictionary, Value};

const HEADER_LEN: usize = 16;
const PROTOCOL_VERSION: u32 = 1;
const MESSAGE_PLIST: u32 = 8;
const MAX_MESSAGE_LEN: usize = 4 * 1024 * 1024;

#[cfg(windows)]
const DEFAULT_ADDRESS: &str = "127.0.0.1:27015";
#[cfg(not(windows))]
const DEFAULT_ADDRESS: &str = "UNIX:/var/run/usbmuxd";

/// An iOS/iPadOS device known to usbmux.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    /// usbmux's handle for the device; changes every time it is plugged in.
    pub id: u64,
    /// The device UDID.
    pub serial: String,
    /// `"USB"` or `"Network"` (Wi-Fi sync).
    pub connection_type: String,
    pub product_id: Option<u64>,
}

impl Device {
    pub fn is_usb(&self) -> bool {
        self.connection_type.eq_ignore_ascii_case("USB")
    }
}

#[derive(Debug)]
pub enum Error {
    /// The usbmux service could not be reached at all.
    ServiceUnavailable {
        address: String,
        source: io::Error,
    },
    Io(io::Error),
    Protocol(String),
    /// usbmux answered `Connect` with a non-zero result code.
    ConnectFailed(i64),
}

impl Error {
    /// True when the device is there but nothing listens on the port.
    pub fn is_connection_refused(&self) -> bool {
        matches!(self, Error::ConnectFailed(3))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::ServiceUnavailable { address, source } => {
                write!(f, "cannot reach the usbmux service at {address}: {source}")
            }
            Error::Io(e) => write!(f, "usbmux I/O error: {e}"),
            Error::Protocol(m) => write!(f, "usbmux protocol error: {m}"),
            Error::ConnectFailed(code) => {
                let meaning = match code {
                    1 => "bad command",
                    2 => "device not found (unplugged?)",
                    3 => "connection refused: nothing is listening on that port on the device",
                    6 => "protocol version mismatch",
                    _ => "unknown error",
                };
                write!(f, "usbmux connect failed with code {code} ({meaning})")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::ServiceUnavailable { source, .. } | Error::Io(source) => Some(source),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

/// A stream to the usbmux service, or (after [`Mux::connect`]) to the device.
#[derive(Debug)]
pub enum MuxStream {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(UnixStream),
}

impl MuxStream {
    pub fn try_clone(&self) -> io::Result<Self> {
        match self {
            MuxStream::Tcp(s) => s.try_clone().map(MuxStream::Tcp),
            #[cfg(unix)]
            MuxStream::Unix(s) => s.try_clone().map(MuxStream::Unix),
        }
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            MuxStream::Tcp(s) => s.set_read_timeout(timeout),
            #[cfg(unix)]
            MuxStream::Unix(s) => s.set_read_timeout(timeout),
        }
    }

    pub fn shutdown(&self) -> io::Result<()> {
        match self {
            MuxStream::Tcp(s) => s.shutdown(std::net::Shutdown::Both),
            #[cfg(unix)]
            MuxStream::Unix(s) => s.shutdown(std::net::Shutdown::Both),
        }
    }
}

impl Read for MuxStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            MuxStream::Tcp(s) => s.read(buf),
            #[cfg(unix)]
            MuxStream::Unix(s) => s.read(buf),
        }
    }
}

impl Write for MuxStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            MuxStream::Tcp(s) => s.write(buf),
            #[cfg(unix)]
            MuxStream::Unix(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            MuxStream::Tcp(s) => s.flush(),
            #[cfg(unix)]
            MuxStream::Unix(s) => s.flush(),
        }
    }
}

/// Entry point: where to find the usbmux service.
#[derive(Debug, Clone)]
pub struct Mux {
    address: String,
}

impl Mux {
    /// Uses `USBMUXD_SOCKET_ADDRESS` if set, else the platform default.
    pub fn from_env() -> Self {
        let address = std::env::var("USBMUXD_SOCKET_ADDRESS")
            .ok()
            .filter(|a| !a.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_ADDRESS.to_string());
        Mux { address }
    }

    /// `host:port` for TCP, or `UNIX:/path` for a Unix socket.
    pub fn with_address(address: impl Into<String>) -> Self {
        Mux {
            address: address.into(),
        }
    }

    pub fn address(&self) -> &str {
        &self.address
    }

    fn open(&self) -> Result<MuxStream, Error> {
        let unavailable = |source| Error::ServiceUnavailable {
            address: self.address.clone(),
            source,
        };
        if let Some(path) = self.address.strip_prefix("UNIX:") {
            #[cfg(unix)]
            {
                return UnixStream::connect(path)
                    .map(MuxStream::Unix)
                    .map_err(unavailable);
            }
            #[cfg(not(unix))]
            {
                let _ = path;
                return Err(unavailable(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "Unix sockets are not supported on this platform",
                )));
            }
        }
        let stream = TcpStream::connect(&self.address).map_err(unavailable)?;
        stream.set_nodelay(true)?;
        Ok(MuxStream::Tcp(stream))
    }

    /// Lists the devices usbmux currently sees.
    pub fn list_devices(&self) -> Result<Vec<Device>, Error> {
        let mut stream = self.open()?;
        write_message(&mut stream, 1, &request("ListDevices"))?;
        let (_, response) = read_message(&mut stream)?;
        parse_device_list(&response)
    }

    /// Opens a TCP tunnel to `port` on the device. The returned stream
    /// carries raw bytes to and from the device.
    pub fn connect(&self, device_id: u64, port: u16) -> Result<MuxStream, Error> {
        let mut stream = self.open()?;
        let mut req = request("Connect");
        req.insert("DeviceID".into(), device_id.into());
        // usbmux expects the port in network byte order (like htons()).
        req.insert("PortNumber".into(), u64::from(port.to_be()).into());
        write_message(&mut stream, 2, &req)?;
        let (_, response) = read_message(&mut stream)?;
        match result_code(&response) {
            Some(0) => Ok(stream),
            Some(code) => Err(Error::ConnectFailed(code)),
            None => Err(Error::Protocol(format!(
                "unexpected reply to Connect: {response:?}"
            ))),
        }
    }
}

fn request(message_type: &str) -> Dictionary {
    let mut d = Dictionary::new();
    d.insert("MessageType".into(), message_type.into());
    d.insert(
        "ClientVersionString".into(),
        concat!("usbmirror ", env!("CARGO_PKG_VERSION")).into(),
    );
    d.insert("ProgName".into(), "usbmirror".into());
    d.insert("kLibUSBMuxVersion".into(), 3u64.into());
    d
}

fn result_code(response: &Dictionary) -> Option<i64> {
    if response.get("MessageType")?.as_string()? != "Result" {
        return None;
    }
    let n = response.get("Number")?;
    n.as_signed_integer()
        .or_else(|| n.as_unsigned_integer().map(|u| u as i64))
}

fn parse_device_list(response: &Dictionary) -> Result<Vec<Device>, Error> {
    let list = response
        .get("DeviceList")
        .and_then(Value::as_array)
        .ok_or_else(|| Error::Protocol(format!("no DeviceList in reply: {response:?}")))?;
    let mut devices = Vec::new();
    for entry in list {
        let Some(entry) = entry.as_dictionary() else {
            continue;
        };
        let Some(props) = entry.get("Properties").and_then(Value::as_dictionary) else {
            continue;
        };
        let id = entry
            .get("DeviceID")
            .or_else(|| props.get("DeviceID"))
            .and_then(Value::as_unsigned_integer);
        let Some(id) = id else { continue };
        let text = |key: &str| {
            props
                .get(key)
                .and_then(Value::as_string)
                .unwrap_or_default()
                .to_string()
        };
        devices.push(Device {
            id,
            serial: text("SerialNumber"),
            connection_type: text("ConnectionType"),
            product_id: props.get("ProductID").and_then(Value::as_unsigned_integer),
        });
    }
    Ok(devices)
}

/// Writes one usbmux plist message. Public so tests can emulate the service.
pub fn write_message<W: Write>(w: &mut W, tag: u32, body: &Dictionary) -> Result<(), Error> {
    let mut xml = Vec::new();
    Value::Dictionary(body.clone())
        .to_writer_xml(&mut xml)
        .map_err(|e| Error::Protocol(format!("encoding plist: {e}")))?;
    let mut msg = Vec::with_capacity(HEADER_LEN + xml.len());
    msg.extend_from_slice(&((HEADER_LEN + xml.len()) as u32).to_le_bytes());
    msg.extend_from_slice(&PROTOCOL_VERSION.to_le_bytes());
    msg.extend_from_slice(&MESSAGE_PLIST.to_le_bytes());
    msg.extend_from_slice(&tag.to_le_bytes());
    msg.extend_from_slice(&xml);
    w.write_all(&msg)?;
    w.flush()?;
    Ok(())
}

/// Reads one usbmux plist message, returning its tag and body.
pub fn read_message<R: Read>(r: &mut R) -> Result<(u32, Dictionary), Error> {
    let mut header = [0u8; HEADER_LEN];
    r.read_exact(&mut header)?;
    let field = |i: usize| u32::from_le_bytes(header[i * 4..i * 4 + 4].try_into().unwrap());
    let (len, _version, kind, tag) = (field(0) as usize, field(1), field(2), field(3));
    if !(HEADER_LEN..=MAX_MESSAGE_LEN).contains(&len) {
        return Err(Error::Protocol(format!("bad message length {len}")));
    }
    if kind != MESSAGE_PLIST {
        return Err(Error::Protocol(format!("unsupported message type {kind}")));
    }
    let mut body = vec![0u8; len - HEADER_LEN];
    r.read_exact(&mut body)?;
    let value = Value::from_reader(Cursor::new(body))
        .map_err(|e| Error::Protocol(format!("decoding plist: {e}")))?;
    let dict = value
        .into_dictionary()
        .ok_or_else(|| Error::Protocol("plist is not a dictionary".into()))?;
    Ok((tag, dict))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_round_trip() {
        let req = request("ListDevices");
        let mut buf = Vec::new();
        write_message(&mut buf, 42, &req).unwrap();
        assert_eq!(
            u32::from_le_bytes(buf[0..4].try_into().unwrap()) as usize,
            buf.len()
        );
        assert_eq!(&buf[4..12], &[1, 0, 0, 0, 8, 0, 0, 0]);
        let (tag, back) = read_message(&mut Cursor::new(buf)).unwrap();
        assert_eq!(tag, 42);
        assert_eq!(back, req);
    }

    #[test]
    fn port_is_sent_in_network_byte_order() {
        // 7655 = 0x1DE7, htons -> 0xE71D = 59165 on little-endian hosts.
        assert_eq!(
            u64::from(7655u16.to_be()),
            if cfg!(target_endian = "little") {
                59165
            } else {
                7655
            }
        );
    }

    #[test]
    fn parses_device_list() {
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>DeviceList</key><array>
    <dict>
      <key>DeviceID</key><integer>3</integer>
      <key>MessageType</key><string>Attached</string>
      <key>Properties</key><dict>
        <key>ConnectionType</key><string>USB</string>
        <key>DeviceID</key><integer>3</integer>
        <key>ProductID</key><integer>4776</integer>
        <key>SerialNumber</key><string>00008103-000A1B2C3D4E5F6A</string>
      </dict>
    </dict>
    <dict>
      <key>DeviceID</key><integer>9</integer>
      <key>MessageType</key><string>Attached</string>
      <key>Properties</key><dict>
        <key>ConnectionType</key><string>Network</string>
        <key>SerialNumber</key><string>abc</string>
      </dict>
    </dict>
  </array>
</dict></plist>"#;
        let dict = Value::from_reader(Cursor::new(&xml[..]))
            .unwrap()
            .into_dictionary()
            .unwrap();
        let devices = parse_device_list(&dict).unwrap();
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].id, 3);
        assert!(devices[0].is_usb());
        assert_eq!(devices[0].product_id, Some(4776));
        assert!(!devices[1].is_usb());
    }

    #[test]
    fn result_codes() {
        let mut ok = Dictionary::new();
        ok.insert("MessageType".into(), "Result".into());
        ok.insert("Number".into(), 0u64.into());
        assert_eq!(result_code(&ok), Some(0));
        ok.insert("Number".into(), 3u64.into());
        assert_eq!(result_code(&ok), Some(3));
        assert!(Error::ConnectFailed(3).is_connection_refused());
    }
}
