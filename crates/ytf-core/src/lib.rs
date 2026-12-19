#![allow(nonstandard_style)]
#![allow(unused_parens)]

pub mod cors;
pub mod ffi;
pub mod hls;
pub mod wrappers;

pub use innertube_rs;
pub use innertube_rs::Innertube;

#[derive(Debug, Clone)]
pub enum ErrorKind {
	BadRequest,
	ServiceUnavailable,
	BadGateway,
	Internal
}

#[derive(Debug, Clone)]
pub struct ApiError {
	pub kind: ErrorKind,
	pub message: String
}

impl ApiError {
	pub fn badRequest(message: impl Into<String>) -> Self {
		return Self {
			kind: ErrorKind::BadRequest,
			message: message.into()
		};
	}

	pub fn serviceUnavailable(message: impl Into<String>) -> Self {
		return Self {
			kind: ErrorKind::ServiceUnavailable,
			message: message.into()
		};
	}

	pub fn badGateway(message: impl Into<String>) -> Self {
		return Self {
			kind: ErrorKind::BadGateway,
			message: message.into()
		};
	}

	pub fn internal(message: impl Into<String>) -> Self {
		return Self {
			kind: ErrorKind::Internal,
			message: message.into()
		};
	}
}

impl std::fmt::Display for ApiError {
	fn fmt(
		&self,
		f: &mut std::fmt::Formatter<'_>
	) -> std::fmt::Result {
		return write!(f, "{}", self.message);
	}
}

impl std::error::Error for ApiError {}
