use std::{fs, io, path::Path};

use crate::{valid_hex, valid_token};

pub fn default_token() -> Option<&'static str> {
    option_env!("PULSAR_DEFAULT_TOKEN").filter(|token| valid_hex(token, 64))
}

pub fn read_token_file(path: &Path) -> io::Result<String> {
    let token = fs::read_to_string(path)?;
    let token = token.trim();
    if !valid_token(token) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "access token file must contain one valid Bearer token",
        ));
    }
    Ok(token.to_owned())
}
