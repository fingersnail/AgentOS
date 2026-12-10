use alloc::{
    boxed::Box,
    string::{String, ToString},
    vec,
    vec::Vec,
};
use iface_display::DisplayAssets;
use iface_http::{Error, Request, Responder, ResponseHead, WebSocket};
use iface_object::{ObjectError, ObjectVersion};

use crate::records::package::{valid_media_type, valid_segment};
use crate::wire::{parse_id, parse_version};

pub const SOCKET_PATH: &str = "/ws/v1";
const PAGE_POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; frame-src 'self'; img-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";
// Also sandbox the document when someone opens a package URL directly.
const PACKAGE_POLICY: &str = "sandbox allow-scripts; default-src 'none'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; font-src 'self' data:; media-src 'self' data: blob:; base-uri 'none'; form-action 'none'; frame-ancestors 'self'";

pub enum HttpAction {
    Respond(ResponseHead, Vec<u8>),
    Upgrade,
}

impl HttpAction {
    /// If the responder is busy, retry this same response without reloading its asset.
    pub fn send(&self, responder: &mut dyn Responder) -> Result<Option<Box<dyn WebSocket>>, Error> {
        match self {
            Self::Respond(head, body) => {
                responder.respond(head, body)?;
                Ok(None)
            }
            Self::Upgrade => responder.upgrade(None).map(Some),
        }
    }
}

fn header<'a>(request: &'a Request, name: &str) -> Option<&'a str> {
    let mut values = request
        .headers
        .iter()
        .filter(|(key, _)| key.eq_ignore_ascii_case(name));
    let value = core::str::from_utf8(&values.next()?.1).ok()?.trim();
    if values.next().is_some() {
        None
    } else {
        Some(value)
    }
}

fn allowed_origin(request: &Request) -> bool {
    let Some(host) = header(request, "host") else {
        return false;
    };
    if host.is_empty() {
        return false;
    }
    // Browsers always send Origin. Native clients (including QEMU scenarios)
    // may omit it. A supplied opaque, repeated or foreign origin is rejected.
    if !request
        .headers
        .iter()
        .any(|(key, _)| key.eq_ignore_ascii_case("origin"))
    {
        return true;
    }
    let Some(origin) = header(request, "origin") else {
        return false;
    };
    let authority = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"));
    authority.is_some_and(|authority| authority.eq_ignore_ascii_case(host))
}

fn decode_component(encoded: &str) -> Option<String> {
    let mut bytes = encoded.bytes();
    let mut decoded = Vec::with_capacity(encoded.len());
    while let Some(byte) = bytes.next() {
        let byte = if byte == b'%' {
            let high = char::from(bytes.next()?).to_digit(16)?;
            let low = char::from(bytes.next()?).to_digit(16)?;
            (high * 16 + low) as u8
        } else {
            byte
        };
        decoded.push(byte);
    }
    String::from_utf8(decoded).ok()
}

fn decode_segment(encoded: &str) -> Option<String> {
    let name = decode_component(encoded)?;
    valid_segment(&name).then_some(name)
}

fn package_path(path: &str) -> Option<(ObjectVersion, String)> {
    let mut parts = path.strip_prefix("/display/")?.split('/');
    let id = parse_id(&decode_component(parts.next()?)?)?;
    let version = parse_version(parts.next()?)?;
    let mut name = decode_segment(parts.next()?)?;
    for part in parts {
        name.push('/');
        name.push_str(&decode_segment(part)?);
    }
    Some((ObjectVersion { id, version }, name))
}

fn response(
    request: &Request,
    status: u16,
    media_type: &str,
    bytes: Vec<u8>,
    policy: &str,
) -> HttpAction {
    let mut headers = vec![
        ("Content-Type".into(), media_type.as_bytes().into()),
        (
            "Content-Length".into(),
            bytes.len().to_string().into_bytes(),
        ),
        ("Content-Security-Policy".into(), policy.as_bytes().into()),
        ("X-Content-Type-Options".into(), b"nosniff".into()),
        ("Referrer-Policy".into(), b"no-referrer".into()),
    ];
    if status == 405 {
        let allow = if request.target.split('?').next() == Some(SOCKET_PATH) {
            &b"GET"[..]
        } else {
            &b"GET, HEAD"[..]
        };
        headers.push(("Allow".into(), allow.into()));
    }
    if status == 426 {
        headers.push(("Upgrade".into(), b"websocket".into()));
    }
    let body = if request.method == "HEAD" {
        Vec::new()
    } else {
        bytes
    };
    HttpAction::Respond(ResponseHead { status, headers }, body)
}

fn error(request: &Request, status: u16, message: &str) -> HttpAction {
    response(
        request,
        status,
        "text/plain; charset=utf-8",
        message.as_bytes().into(),
        PAGE_POLICY,
    )
}

/// Serve embedded UI assets or a file from a pinned display package. The net
/// responder owns the handshake, frame boundaries, masking and connection.
pub fn route(request: &Request, packages: &dyn DisplayAssets) -> HttpAction {
    let path = request.target.split('?').next().unwrap_or("");
    if request.method != "GET" && request.method != "HEAD" {
        return error(request, 405, "Method not allowed");
    }
    if path == SOCKET_PATH {
        if request.method != "GET" {
            return error(request, 405, "Upgrade requires GET");
        }
        if !header(request, "upgrade").is_some_and(|s| s.eq_ignore_ascii_case("websocket")) {
            return error(request, 426, "WebSocket upgrade required");
        }
        return if allowed_origin(request) {
            HttpAction::Upgrade
        } else {
            error(request, 403, "Origin rejected")
        };
    }
    let (media_type, bytes): (&str, &[u8]) = match path {
        "/" => (
            "text/html; charset=utf-8",
            include_bytes!("../assets/index.html"),
        ),
        "/ui.css" => (
            "text/css; charset=utf-8",
            include_bytes!("../assets/ui.css"),
        ),
        "/ui.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("../assets/ui.js"),
        ),
        "/attachments.mjs" => (
            "text/javascript; charset=utf-8",
            include_bytes!("../assets/attachments.mjs"),
        ),
        "/display-bridge.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("../assets/display-bridge.js"),
        ),
        _ => {
            let Some((revision, name)) = package_path(path) else {
                return error(request, 404, "File not found");
            };
            return match packages.asset(&revision, &name) {
                Ok(asset) if valid_media_type(&asset.media_type) => {
                    let mut action =
                        response(request, 200, &asset.media_type, asset.body, PACKAGE_POLICY);
                    // Module scripts and fonts in a sandbox have an opaque origin.
                    if let HttpAction::Respond(head, _) = &mut action {
                        head.headers
                            .push(("Access-Control-Allow-Origin".into(), b"*".into()));
                    }
                    action
                }
                Err(ObjectError::NotFound) => {
                    error(request, 404, "Display version or file not found")
                }
                _ => error(request, 500, "Package read failed"),
            };
        }
    };
    response(request, 200, media_type, bytes.into(), PAGE_POLICY)
}
