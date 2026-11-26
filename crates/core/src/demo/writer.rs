use crate::demo::frame::{Frame, HEADER_LEN, MAGIC, frame_header};
use anyhow::{Context, Result, bail};
use std::borrow::Cow;
use std::io::{Seek, SeekFrom, Write};

fn compress_snappy(data: &[u8]) -> Result<Vec<u8>> {
	snap::raw::Encoder::new().compress_vec(data).context("snappy compress")
}

pub struct DemoWriter<W: Write + Seek> {
	out: W,
	pos: u64,
	// Pairs of (source header offset, written offset in output) for file_info and spawn_groups.
	targets: [(u32, Option<u64>); 2],
	header_buf: Vec<u8>,
}

impl<W: Write + Seek> DemoWriter<W> {
	pub fn new(mut out: W, file_info_offset: u32, spawn_groups_offset: u32) -> Result<Self> {
		out.write_all(MAGIC)?;
		out.write_all(&[0; 8])?;
		Ok(Self {
			out,
			pos: HEADER_LEN as u64,
			targets: [(file_info_offset, None), (spawn_groups_offset, None)],
			header_buf: Vec::with_capacity(16),
		})
	}

	fn record(&mut self, origin: Option<usize>) {
		if let Some(origin) = origin {
			for (source_offset, written_offset) in &mut self.targets {
				if *source_offset != 0 && *source_offset as usize == origin {
					*written_offset = Some(self.pos);
				}
			}
		}
	}

	pub fn copy(&mut self, frame: &Frame<'_>) -> Result<()> {
		self.record(Some(frame.offset));
		self.out.write_all(frame.bytes)?;
		self.pos += frame.bytes.len() as u64;
		Ok(())
	}

	pub fn write(
		&mut self,
		source: Option<&Frame<'_>>,
		cmd: u32,
		compressed: bool,
		tick: u32,
		data: &[u8],
	) -> Result<()> {
		let payload: Cow<'_, [u8]> = if compressed {
			Cow::Owned(compress_snappy(data)?)
		} else {
			Cow::Borrowed(data)
		};
		self.record(source.map(|f| f.offset));
		self.header_buf.clear();
		frame_header(&mut self.header_buf, cmd, compressed, tick, payload.len());
		self.out.write_all(&self.header_buf)?;
		self.out.write_all(&payload)?;
		self.pos += (self.header_buf.len() + payload.len()) as u64;
		Ok(())
	}

	pub fn write_tail(&mut self, tail: &[u8]) -> Result<()> {
		self.out.write_all(tail)?;
		self.pos += tail.len() as u64;
		Ok(())
	}

	pub fn finish(mut self) -> Result<(W, u64)> {
		let mut header = [0u8; 8];
		for (i, &(source_offset, written_offset)) in self.targets.iter().enumerate() {
			let new_offset = match (source_offset, written_offset) {
				(0, _) => 0,
				(_, Some(pos)) => u32::try_from(pos).context("output exceeds 4 GiB header offset range")?,
				(_, None) => bail!("header offset {source_offset} does not point at a written frame"),
			};
			header[i * 4..i * 4 + 4].copy_from_slice(&new_offset.to_le_bytes());
		}
		self.out.seek(SeekFrom::Start(8))?;
		self.out.write_all(&header)?;
		self.out.seek(SeekFrom::End(0))?;
		self.out.flush()?;
		Ok((self.out, self.pos))
	}
}
