pub mod bits;
pub mod frame;
pub mod netmsg;
pub mod packet;
pub mod pb;
pub mod stringtable;
pub mod verify;
pub mod writer;

pub use frame::{Demo, Frame, cmd};
pub use netmsg::{NetMessage, Stream};
pub use writer::DemoWriter;

pub fn format_patch(patch: i32) -> String {
	if patch >= 10_000 {
		format!(
			"{}.{}.{}.{}",
			patch / 10_000,
			(patch / 100) % 100,
			(patch / 10) % 10,
			patch % 10
		)
	} else {
		patch.to_string()
	}
}
