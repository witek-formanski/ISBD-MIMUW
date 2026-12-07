//! RFC 4180 CSV reader. Empty lines are skipped (so a single empty field must be written as
//! `""`), a quote inside an unquoted field is a normal character, a UTF-8 BOM is ignored.

use std::fmt;
use std::io::{self, BufRead};

/// All fields in one buffer, like `proj2::VarcharColumn`.
#[derive(Debug, Default)]
pub struct CsvRecord {
    data: String,
    ends: Vec<usize>,
}

impl CsvRecord {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.ends.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }

    pub fn get(&self, index: usize) -> Option<&str> {
        let end = *self.ends.get(index)?;
        let start = if index == 0 { 0 } else { self.ends[index - 1] };
        Some(&self.data[start..end])
    }

    pub fn iter(&self) -> impl Iterator<Item = &str> {
        (0..self.len()).map(|index| self.get(index).expect("index is in range"))
    }
}

#[derive(Debug)]
pub enum CsvError {
    Io(io::Error),
    Syntax { line: u64, message: &'static str },
}

impl fmt::Display for CsvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "cannot read CSV file: {error}"),
            Self::Syntax { line, message } => write!(f, "CSV line {line}: {message}"),
        }
    }
}

impl std::error::Error for CsvError {}

impl From<io::Error> for CsvError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    FieldStart,
    Unquoted,
    Quoted,
    QuoteInQuoted,
}

pub struct CsvReader<R> {
    reader: R,
    line: Vec<u8>,
    lines_read: u64,
    record_line: u64,
}

impl<R: BufRead> CsvReader<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            line: Vec::new(),
            lines_read: 0,
            record_line: 0,
        }
    }

    /// Line (from 1) where the last record started, a record can span several lines.
    pub fn record_line(&self) -> u64 {
        self.record_line
    }

    pub fn read_record(&mut self, record: &mut CsvRecord) -> Result<bool, CsvError> {
        let mut bytes = std::mem::take(&mut record.data).into_bytes();
        bytes.clear();
        record.ends.clear();

        loop {
            if !self.next_line()? {
                record.data = String::from_utf8(bytes).expect("buffer is empty");
                return Ok(false);
            }
            if !split_line_end(&self.line).0.is_empty() {
                break;
            }
        }
        self.record_line = self.lines_read;

        let mut state = State::FieldStart;
        loop {
            let (content, line_end) = split_line_end(&self.line);
            for &byte in content {
                state = match (state, byte) {
                    (State::FieldStart, b'"') => State::Quoted,
                    (State::FieldStart | State::Unquoted, b',') | (State::QuoteInQuoted, b',') => {
                        record.ends.push(bytes.len());
                        State::FieldStart
                    }
                    (State::FieldStart | State::Unquoted, _) => {
                        bytes.push(byte);
                        State::Unquoted
                    }
                    (State::Quoted, b'"') => State::QuoteInQuoted,
                    (State::Quoted, _) => {
                        bytes.push(byte);
                        State::Quoted
                    }
                    (State::QuoteInQuoted, b'"') => {
                        bytes.push(b'"');
                        State::Quoted
                    }
                    (State::QuoteInQuoted, _) => {
                        return Err(self.syntax_error("unexpected character after closing quote"));
                    }
                };
            }
            if state != State::Quoted {
                record.ends.push(bytes.len());
                break;
            }
            // newline inside a quoted field
            bytes.extend_from_slice(line_end);
            if line_end.is_empty() || !self.next_line()? {
                return Err(self.syntax_error("unterminated quoted field"));
            }
        }

        record.data =
            String::from_utf8(bytes).map_err(|_| self.syntax_error("record is not valid UTF-8"))?;
        Ok(true)
    }

    fn next_line(&mut self) -> io::Result<bool> {
        self.line.clear();
        if self.reader.read_until(b'\n', &mut self.line)? == 0 {
            return Ok(false);
        }
        if self.lines_read == 0 && self.line.starts_with(b"\xef\xbb\xbf") {
            self.line.drain(..3);
        }
        self.lines_read += 1;
        Ok(true)
    }

    fn syntax_error(&self, message: &'static str) -> CsvError {
        CsvError::Syntax {
            line: self.record_line,
            message,
        }
    }
}

fn split_line_end(line: &[u8]) -> (&[u8], &[u8]) {
    let content_len = if line.ends_with(b"\r\n") {
        line.len() - 2
    } else if line.ends_with(b"\n") {
        line.len() - 1
    } else {
        line.len()
    };
    line.split_at(content_len)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(input: &str) -> Result<Vec<Vec<String>>, CsvError> {
        let mut reader = CsvReader::new(input.as_bytes());
        let mut record = CsvRecord::new();
        let mut records = Vec::new();
        while reader.read_record(&mut record)? {
            records.push(record.iter().map(str::to_owned).collect());
        }
        Ok(records)
    }

    #[test]
    fn plain_records_with_both_line_ends() {
        assert_eq!(
            parse("a,b,c\r\n1,,3\n,x,\n").unwrap(),
            [vec!["a", "b", "c"], vec!["1", "", "3"], vec!["", "x", ""]]
        );
        assert_eq!(parse("a,b").unwrap(), [vec!["a", "b"]]);
        assert!(parse("").unwrap().is_empty());
    }

    #[test]
    fn quoted_fields() {
        assert_eq!(
            parse("\"a,b\",\"say \"\"hi\"\"\",\"\"\n").unwrap(),
            [vec!["a,b", "say \"hi\"", ""]]
        );
        assert_eq!(
            parse("\"multi\nline\",x\r\n\"crlf\r\ninside\",y").unwrap(),
            [vec!["multi\nline", "x"], vec!["crlf\r\ninside", "y"]]
        );
        assert_eq!(
            parse("5\" screen,ok\n").unwrap(),
            [vec!["5\" screen", "ok"]]
        );
    }

    #[test]
    fn blank_lines_and_bom_are_skipped() {
        assert_eq!(
            parse("\u{feff}id\n\n1\r\n\r\n\"\"\n").unwrap(),
            [vec!["id"], vec!["1"], vec![""]]
        );
    }

    #[test]
    fn reports_errors_with_line_numbers() {
        let error = parse("a\nb\n\"open\nstill open").unwrap_err();
        assert!(matches!(error, CsvError::Syntax { line: 3, .. }));
        assert_eq!(error.to_string(), "CSV line 3: unterminated quoted field");

        let error = parse("ok\n\"a\"b\n").unwrap_err();
        assert!(matches!(error, CsvError::Syntax { line: 2, .. }));

        let mut reader = CsvReader::new(&b"ok\n\xff\n"[..]);
        let mut record = CsvRecord::new();
        assert!(reader.read_record(&mut record).unwrap());
        assert!(matches!(
            reader.read_record(&mut record),
            Err(CsvError::Syntax { line: 2, .. })
        ));
    }

    #[test]
    fn record_line_points_at_record_start() {
        let mut reader = CsvReader::new("a\n\n\"x\ny\"\nz\n".as_bytes());
        let mut record = CsvRecord::new();
        let mut lines = Vec::new();
        while reader.read_record(&mut record).unwrap() {
            lines.push(reader.record_line());
        }
        assert_eq!(lines, [1, 3, 5]);
    }
}
