use crate::error::{CoreError, CoreResult};

/// 单个 protobuf 字段（bytes 已拷贝，生命周期简单）。group 字段会被跳过不产出。
#[derive(Debug, Clone, PartialEq)]
pub struct Field {
    pub number: u32,
    pub wire_type: u8,
    pub varint_value: u64,
    pub bytes: Vec<u8>,
}
impl Field {
    pub fn as_str(&self) -> Option<&str> {
        if self.wire_type == 2 {
            std::str::from_utf8(&self.bytes).ok()
        } else {
            None
        }
    }
    pub fn as_i64(&self) -> i64 {
        self.varint_value as i64
    }
}

struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}
impl<'a> Cursor<'a> {
    fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }
    fn read_varint(&mut self) -> CoreResult<u64> {
        let mut result: u64 = 0;
        let mut shift = 0u32;
        loop {
            if self.pos >= self.data.len() {
                return Err(wire_err("varint 截断"));
            }
            let byte = self.data[self.pos];
            self.pos += 1;
            if shift < 64 {
                result |= ((byte & 0x7f) as u64) << shift;
            }
            if byte & 0x80 == 0 {
                break;
            }
            shift += 7;
            if shift >= 70 {
                return Err(wire_err("varint 过长"));
            }
        }
        Ok(result)
    }
    fn read_bytes(&mut self, len: usize) -> CoreResult<&'a [u8]> {
        if len > self.remaining() {
            return Err(wire_err("length-delimited 超界"));
        }
        let s = &self.data[self.pos..self.pos + len];
        self.pos += len;
        Ok(s)
    }
    fn skip(&mut self, wire: u8) -> CoreResult<()> {
        match wire {
            0 => {
                self.read_varint()?;
            }
            1 => {
                self.read_bytes(8)?;
            }
            5 => {
                self.read_bytes(4)?;
            }
            2 => {
                let len = to_len(self.read_varint()?)?;
                self.read_bytes(len)?;
            }
            _ => return Err(wire_err("未知 wire type")),
        }
        Ok(())
    }
    /// 跳过 group（已读到起始 tag 的后续内容），直到同字段号的结束 tag。
    /// 迭代实现（显式栈）并限制嵌套深度，避免恶意数据导致栈溢出。
    fn skip_group(&mut self, group_number: u32) -> CoreResult<()> {
        let mut stack: Vec<u32> = vec![group_number];
        while let Some(&current) = stack.last() {
            if self.pos >= self.data.len() {
                return Err(wire_err("group 未闭合"));
            }
            let tag = self.read_varint()?;
            let number = tag_number(tag)?;
            let wire = (tag & 7) as u8;
            match wire {
                4 => {
                    if number != current {
                        return Err(wire_err("group 结束字段号不匹配"));
                    }
                    stack.pop();
                }
                3 => {
                    if stack.len() >= MAX_GROUP_DEPTH {
                        return Err(wire_err("group 嵌套过深"));
                    }
                    stack.push(number);
                }
                _ => self.skip(wire)?,
            }
        }
        Ok(())
    }
}
/// group 最大嵌套深度（QQ 实际数据不使用 group，仅做容错跳过）。
const MAX_GROUP_DEPTH: usize = 32;

fn wire_err(m: &str) -> CoreError {
    CoreError::InvalidWire(m.to_string())
}

/// protobuf 字段号上限（2^29 - 1）。
const MAX_FIELD_NUMBER: u64 = (1 << 29) - 1;

/// 从 tag 取字段号；超出 protobuf 合法范围返回错误，避免 `as u32` 截断后误匹配。
fn tag_number(tag: u64) -> CoreResult<u32> {
    let n = tag >> 3;
    if n > MAX_FIELD_NUMBER {
        return Err(wire_err("字段号超界"));
    }
    Ok(n as u32)
}

/// length-delimited 长度转 usize；32 位平台上超界返回错误而非截断。
fn to_len(v: u64) -> CoreResult<usize> {
    usize::try_from(v).map_err(|_| wire_err("length-delimited 长度超界"))
}

/// 解析顶层 protobuf 字段。遇到 group 跳过；畸形数据返回错误（调用方降级），绝不 panic。
pub fn parse_fields(data: &[u8]) -> CoreResult<Vec<Field>> {
    let mut cur = Cursor { data, pos: 0 };
    let mut out = Vec::new();
    while cur.pos < cur.data.len() {
        let tag = cur.read_varint()?;
        let number = tag_number(tag)?;
        let wire = (tag & 7) as u8;
        if number == 0 {
            return Err(wire_err("字段号为 0"));
        }
        match wire {
            0 => {
                let v = cur.read_varint()?;
                out.push(Field {
                    number,
                    wire_type: 0,
                    varint_value: v,
                    bytes: Vec::new(),
                });
            }
            1 | 5 => {
                let b = cur.read_bytes(if wire == 1 { 8 } else { 4 })?;
                out.push(Field {
                    number,
                    wire_type: wire,
                    varint_value: 0,
                    bytes: b.to_vec(),
                });
            }
            2 => {
                let len = to_len(cur.read_varint()?)?;
                let b = cur.read_bytes(len)?;
                out.push(Field {
                    number,
                    wire_type: 2,
                    varint_value: 0,
                    bytes: b.to_vec(),
                });
            }
            3 => {
                cur.skip_group(number)?;
            }
            4 => return Err(wire_err("意外的 group 结束")),
            _ => return Err(wire_err("非法 wire type")),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_varint_and_bytes() {
        // field 1 varint 150; field 2 bytes "hi"
        let data = [0x08u8, 0x96, 0x01, 0x12, 0x02, b'h', b'i'];
        let f = parse_fields(&data).unwrap();
        assert_eq!(f.len(), 2);
        assert_eq!(f[0].varint_value, 150);
        assert_eq!(f[1].as_str(), Some("hi"));
    }
    #[test]
    fn skips_group() {
        // field 5 group { field 1 varint 7 } field 1 varint 9
        let data = [0x2bu8, 0x08, 0x07, 0x2c, 0x08, 0x09];
        let f = parse_fields(&data).unwrap();
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].varint_value, 9);
    }
    #[test]
    fn deeply_nested_group_is_error_not_stack_overflow() {
        // 100 万层 field 1 group start（0x0B）
        let data = vec![0x0Bu8; 1_000_000];
        assert!(parse_fields(&data).is_err());
        // 合法的浅嵌套仍可跳过：group5{ group6{ } } field1=9
        let ok = [0x2bu8, 0x33, 0x34, 0x2c, 0x08, 0x09];
        let f = parse_fields(&ok).unwrap();
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].varint_value, 9);
    }
    #[test]
    fn oversized_field_number_is_error() {
        // tag = (2^32 + 1) << 3：as u32 截断后会变成字段 1，应报错
        let mut data = Vec::new();
        let mut v: u64 = ((1u64 << 32) + 1) << 3;
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            data.push(b);
            if v == 0 {
                break;
            }
        }
        data.push(0x01);
        assert!(parse_fields(&data).is_err());
        // 最大合法字段号 2^29-1 仍可解析
        let max = MAX_FIELD_NUMBER << 3;
        let mut data = Vec::new();
        let mut v = max;
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            data.push(b);
            if v == 0 {
                break;
            }
        }
        data.push(0x05);
        let f = parse_fields(&data).unwrap();
        assert_eq!(f[0].number as u64, MAX_FIELD_NUMBER);
    }
    #[test]
    fn huge_length_is_error() {
        // field 2 bytes, len = u64::MAX
        let mut data = vec![0x12u8];
        data.extend_from_slice(&[0xff; 9]);
        data.push(0x01);
        assert!(parse_fields(&data).is_err());
    }
    #[test]
    fn truncated_is_error_not_panic() {
        assert!(parse_fields(&[0x12u8, 0x05, b'a']).is_err());
        assert!(parse_fields(&[0x08u8, 0x80]).is_err());
    }
}
