const SLOT_COUNT: usize = 16_384;
const WORDS: usize = SLOT_COUNT / 64;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SlotSet {
    bits: [u64; WORDS],
}

impl SlotSet {
    pub fn parse(input: &str) -> Result<Self, String> {
        if input.is_empty() {
            return Err("slot ranges must not be empty".into());
        }
        let mut set = Self::empty();
        for token in input.split(',') {
            let (start, end) = parse_range(token)?;
            set.add_range(start, end);
        }
        Ok(set)
    }

    fn empty() -> Self {
        Self { bits: [0; WORDS] }
    }

    fn add_range(&mut self, start: u16, end: u16) {
        for slot in start..=end {
            let index = slot as usize;
            self.bits[index / 64] |= 1u64 << (index % 64);
        }
    }

    pub fn contains(&self, slot: u16) -> bool {
        let index = slot as usize;
        index < SLOT_COUNT && (self.bits[index / 64] & (1u64 << (index % 64))) != 0
    }
}

fn parse_range(token: &str) -> Result<(u16, u16), String> {
    let token = token.trim();
    if token.is_empty() {
        return Err("empty slot range".into());
    }
    let mut parts = token.split('-');
    let start_text = parts.next().unwrap_or_default();
    let end_text = parts.next();
    if parts.next().is_some() {
        return Err(format!("invalid slot range '{}': expected N or A-B", token));
    }
    let start = parse_slot(start_text, token)?;
    let end = match end_text {
        Some(text) => parse_slot(text, token)?,
        None => start,
    };
    if start > end {
        return Err(format!(
            "invalid slot range '{}': start slot is greater than end slot",
            token
        ));
    }
    Ok((start, end))
}

fn parse_slot(text: &str, token: &str) -> Result<u16, String> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("invalid slot range '{}': expected N or A-B", token));
    }
    let value = text
        .parse::<u32>()
        .map_err(|_| format!("invalid slot range '{}': slot value is too large", token))?;
    if value as usize >= SLOT_COUNT {
        return Err(format!(
            "invalid slot range '{}': slots must be between 0 and 16383",
            token
        ));
    }
    Ok(value as u16)
}
