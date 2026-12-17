//! The data v1 ABI rejects extension fields, including within files. Use
//! protocol types directly and restrict only the accepted keys at this edge.
use super::*;
use core::fmt;
use serde::{
    Deserialize, Deserializer,
    de::{Error, MapAccess, Visitor},
};

struct Strict<T>(T);
struct Keys<T>(core::marker::PhantomData<T>);
impl<'de, T> Deserialize<'de> for Strict<T>
where
    Keys<T>: Visitor<'de, Value = T>,
{
    fn deserialize<D: Deserializer<'de>>(d: D) -> core::result::Result<Self, D::Error> {
        d.deserialize_map(Keys(core::marker::PhantomData))
            .map(Strict)
    }
}

impl<'de> Visitor<'de> for Keys<File> {
    type Value = File;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("file")
    }
    fn visit_map<M: MapAccess<'de>>(self, mut fields: M) -> core::result::Result<File, M::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Key {
            Mode,
            DataB64,
        }
        let (mut mode, mut data) = (None, None);
        while let Some(k) = fields.next_key::<Key>()? {
            match k {
                Key::Mode if mode.is_none() => mode = Some(fields.next_value()?),
                Key::DataB64 if data.is_none() => data = Some(fields.next_value()?),
                _ => return Err(M::Error::custom("duplicate file field")),
            }
        }
        Ok(File {
            mode: mode.ok_or_else(|| M::Error::missing_field("mode"))?,
            data_b64: data.ok_or_else(|| M::Error::missing_field("data_b64"))?,
        })
    }
}

impl<'de> Visitor<'de> for Keys<BTreeMap<String, File>> {
    type Value = BTreeMap<String, File>;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("workspace files")
    }
    fn visit_map<M: MapAccess<'de>>(
        self,
        mut fields: M,
    ) -> core::result::Result<Self::Value, M::Error> {
        let mut files = BTreeMap::new();
        while let Some((p, Strict(file))) = fields.next_entry::<String, Strict<File>>()? {
            files.insert(p, file);
        }
        Ok(files)
    }
}

impl<'de> Visitor<'de> for Keys<Request> {
    type Value = Request;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("data v1 request")
    }
    fn visit_map<M: MapAccess<'de>>(
        self,
        mut fields: M,
    ) -> core::result::Result<Request, M::Error> {
        #[derive(Clone, Copy, Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Key {
            V,
            Argv,
            Cwd,
            Env,
            StdinB64,
            Files,
            Dirs,
        }
        let mut r = Request::default();
        let mut seen = 0u8;
        while let Some(k) = fields.next_key::<Key>()? {
            let bit = 1 << k as u8;
            if seen & bit != 0 {
                return Err(M::Error::custom("duplicate request field"));
            }
            seen |= bit;
            match k {
                Key::V => r.v = fields.next_value()?,
                Key::Argv => r.argv = fields.next_value()?,
                Key::Cwd => r.cwd = fields.next_value()?,
                Key::Env => r.env = fields.next_value()?,
                Key::StdinB64 => r.stdin_b64 = fields.next_value()?,
                Key::Dirs => r.dirs = fields.next_value()?,
                Key::Files => r.files = fields.next_value::<Strict<BTreeMap<String, File>>>()?.0,
            }
        }
        for k in [Key::V, Key::Argv, Key::Cwd] {
            if seen & (1 << k as u8) == 0 {
                return Err(M::Error::custom("missing request field"));
            }
        }
        Ok(r)
    }
}
pub(super) fn wire(r: NativeResponse) -> Reply {
    Reply {
        v: r.v,
        status: r.status,
        stdout_b64: B64.encode(r.stdout),
        stderr_b64: B64.encode(r.stderr),
        writes: r
            .writes
            .into_iter()
            .map(|(p, f)| {
                (
                    p,
                    File {
                        mode: f.mode,
                        data_b64: B64.encode(f.data),
                    },
                )
            })
            .collect(),
        mkdirs: r.mkdirs,
        removes: r.removes,
    }
}
fn native(r: Cow<'_, Request>) -> Result<NativeRequest> {
    if r.files.len() + r.dirs.len() > 4096 {
        return Err("invalid request".into());
    }
    let mut size = r.stdin_b64.len();
    let mut request = NativeRequest {
        v: r.v,
        ..Default::default()
    };
    let mut file = |p: String, f: &File| -> Result<()> {
        // Reject the encoded total before allocating the decoded storage.
        size = size.saturating_add(f.data_b64.len());
        if size > LIMIT * 2 {
            return Err("input limit".into());
        }
        request.files.insert(
            p,
            NativeFile {
                mode: f.mode,
                data: decode(&f.data_b64)?,
            },
        );
        Ok(())
    };
    match r {
        Cow::Borrowed(r) => {
            for (p, f) in &r.files {
                file(p.clone(), f)?;
            }
            request.cwd = r.cwd.clone();
            request.env = r.env.clone();
            request.dirs = r.dirs.clone();
            request.stdin = decode(&r.stdin_b64)?;
        }
        Cow::Owned(r) => {
            for (p, f) in r.files {
                file(p, &f)?;
            }
            request.cwd = r.cwd;
            request.env = r.env;
            request.dirs = r.dirs;
            request.stdin = decode(&r.stdin_b64)?;
        }
    }
    Ok(request)
}
pub(super) fn legacy(mut r: Cow<'_, Request>, ctx: protocol::Context) -> Option<Reply> {
    let owned;
    let argv = match &mut r {
        Cow::Borrowed(r) => &r.argv,
        Cow::Owned(r) => {
            owned = core::mem::take(&mut r.argv);
            &owned
        }
    };
    let plan = prepare(argv)?;
    if (ctx.cancelled)() {
        return Some(wire(failure(130, "cancelled")));
    }
    Some(wire(match native(r) {
        Ok(r) => plan.invoke(r, ctx),
        Err(e) => plan.error(&e),
    }))
}
pub fn execute(r: &Request) -> Option<Reply> {
    legacy(Cow::Borrowed(r), Default::default())
}
pub fn invoke(request: &[u8]) -> Option<Vec<u8>> {
    invoke_with_cancel(request, &|| false)
}
pub fn invoke_with_cancel(request: &[u8], cancelled: Cancel) -> Option<Vec<u8>> {
    let reply = match (request.len() <= 3 * LIMIT)
        .then(|| serde_json::from_slice::<Strict<Request>>(request).ok())
        .flatten()
    {
        Some(Strict(r)) => legacy(
            Cow::Owned(r),
            protocol::Context {
                cancelled,
                ..Default::default()
            },
        )?,
        None => wire(failure(2, "invalid request")),
    };
    serde_json::to_vec(&reply).ok()
}
