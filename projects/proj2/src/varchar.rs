use std::io::{self, ErrorKind};

/// All strings of a column in one buffer. Row `i` is `data[offsets[i]..offsets[i + 1]]`,
/// so there is one offset more than rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VarcharColumn {
    data: String,
    offsets: Vec<usize>,
}

impl VarcharColumn {
    pub fn new() -> Self {
        Self::with_capacity(0, 0)
    }

    pub fn with_capacity(rows: usize, bytes: usize) -> Self {
        let mut offsets = Vec::with_capacity(rows + 1);
        offsets.push(0);
        Self {
            data: String::with_capacity(bytes),
            offsets,
        }
    }

    pub fn from_parts(data: String, offsets: Vec<usize>) -> io::Result<Self> {
        if offsets.first() != Some(&0) || offsets.last() != Some(&data.len()) {
            return Err(invalid_input(
                "VARCHAR offsets must start at 0 and end at the data length",
            ));
        }
        if offsets.windows(2).any(|pair| pair[0] > pair[1]) {
            return Err(invalid_input("VARCHAR offsets must not decrease"));
        }
        if offsets.iter().any(|&offset| !data.is_char_boundary(offset)) {
            return Err(invalid_input("VARCHAR offset splits a UTF-8 character"));
        }
        Ok(Self { data, offsets })
    }

    pub fn len(&self) -> usize {
        self.offsets.len() - 1
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn push(&mut self, value: &str) {
        self.push_concat(&[value]);
    }

    /// Pushes `parts` joined together as a single value.
    pub fn push_concat(&mut self, parts: &[&str]) {
        for part in parts {
            self.data.push_str(part);
        }
        self.offsets.push(self.data.len());
    }

    pub fn get(&self, index: usize) -> Option<&str> {
        let start = *self.offsets.get(index)?;
        let end = *self.offsets.get(index + 1)?;
        Some(&self.data[start..end])
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = &str> + '_ {
        self.offsets
            .windows(2)
            .map(|pair| &self.data[pair[0]..pair[1]])
    }

    pub fn data(&self) -> &str {
        &self.data
    }

    pub fn offsets(&self) -> &[usize] {
        &self.offsets
    }
}

impl Default for VarcharColumn {
    fn default() -> Self {
        Self::new()
    }
}

impl<S: AsRef<str>> FromIterator<S> for VarcharColumn {
    fn from_iter<I: IntoIterator<Item = S>>(iter: I) -> Self {
        let iter = iter.into_iter();
        let mut column = Self::with_capacity(iter.size_hint().0, 0);
        for value in iter {
            column.push(value.as_ref());
        }
        column
    }
}

fn invalid_input(message: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strings_share_one_buffer() {
        let column: VarcharColumn = ["ab", "", "żó", "c"].into_iter().collect();
        assert_eq!(column.data(), "abżóc");
        assert_eq!(column.offsets(), [0, 2, 2, 6, 7]);
        assert_eq!(column.len(), 4);
        assert_eq!(column.get(2), Some("żó"));
        assert_eq!(column.get(4), None);
        assert_eq!(column.iter().collect::<Vec<_>>(), ["ab", "", "żó", "c"]);
    }

    #[test]
    fn push_concat_appends_one_value() {
        let mut column = VarcharColumn::new();
        column.push_concat(&["foo", "", "bar"]);
        column.push("x");
        assert_eq!(column.iter().collect::<Vec<_>>(), ["foobar", "x"]);
        assert_eq!(column.offsets(), [0, 6, 7]);
    }

    #[test]
    fn from_parts_checks_offsets() {
        assert!(VarcharColumn::from_parts("abc".into(), vec![0, 1, 3]).is_ok());
        assert!(VarcharColumn::from_parts(String::new(), vec![0]).is_ok());
        assert!(VarcharColumn::from_parts("abc".into(), vec![]).is_err());
        assert!(VarcharColumn::from_parts("abc".into(), vec![1, 3]).is_err());
        assert!(VarcharColumn::from_parts("abc".into(), vec![0, 2]).is_err());
        assert!(VarcharColumn::from_parts("abc".into(), vec![0, 2, 1, 3]).is_err());
        assert!(VarcharColumn::from_parts("ż".into(), vec![0, 1, 2]).is_err());
    }
}
