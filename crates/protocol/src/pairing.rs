use crate::{Control, PAIR_CODE_LEN, PAIR_ID_LEN, valid_hex};

const SHARE_PREFIX: &str = "p1-";

pub struct Pairing {
    pair_id: String,
    code: String,
}

impl Pairing {
    pub fn new(pair_id: String, code: String) -> Option<Self> {
        (valid_hex(&pair_id, PAIR_ID_LEN) && valid_hex(&code, PAIR_CODE_LEN))
            .then_some(Self { pair_id, code })
    }

    pub fn from_share_code(value: &str) -> Option<Self> {
        let (pair_id, code) = value
            .strip_prefix(SHARE_PREFIX)?
            .split_at_checked(PAIR_ID_LEN)?;
        Self::new(pair_id.to_owned(), code.to_owned())
    }

    pub fn pair_id(&self) -> &str {
        &self.pair_id
    }

    pub fn code(&self) -> &str {
        &self.code
    }

    pub fn share_code(&self) -> String {
        format!("{SHARE_PREFIX}{}{}", self.pair_id, self.code)
    }

    pub fn join_request(&self) -> Control {
        Control::Join {
            pair_id: self.pair_id.clone(),
            code: self.code.clone(),
        }
    }

    pub fn register_request(&self) -> Control {
        Control::Register {
            pair_id: self.pair_id.clone(),
            code: self.code.clone(),
        }
    }
}
