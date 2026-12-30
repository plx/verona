//! Reviewed HTTP metadata and message construction failures (#1061).

use ::http::{Error, Method, StatusCode, Version, header, method, status, uri};

use crate::{
    Loggable, Numeric, RenderResult, Visible,
    policy::{Public, Rules},
};

impl Loggable for StatusCode {
    type Policy = Rules<Public>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        self.as_u16().write_visible(out)
    }
}

impl Numeric for StatusCode {
    type Primitive = u16;
}

impl Loggable for Version {
    type Policy = Rules<Public>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        out.text(match *self {
            Self::HTTP_09 => "HTTP/0.9",
            Self::HTTP_10 => "HTTP/1.0",
            Self::HTTP_11 => "HTTP/1.1",
            Self::HTTP_2 => "HTTP/2.0",
            Self::HTTP_3 => "HTTP/3.0",
            _ => "unknown",
        })
    }
}

impl Loggable for Method {
    type Policy = Rules<Public>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        match *self {
            Self::GET
            | Self::HEAD
            | Self::POST
            | Self::PUT
            | Self::DELETE
            | Self::CONNECT
            | Self::OPTIONS
            | Self::TRACE
            | Self::PATCH
            | Self::QUERY => out.text(self.as_str()),
            // Treat even a future standard method as a private child until reviewed.
            _ => out.child(self.as_str()),
        }
    }
}

impl Loggable for Error {
    type Policy = Rules<Public>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        // The HTTP builder erases the concrete rejection. Recover only its kind.
        out.text(if self.is::<method::InvalidMethod>() {
            "invalid_method"
        } else if self.is::<status::InvalidStatusCode>() {
            "invalid_status"
        } else if self.is::<uri::InvalidUri>() || self.is::<uri::InvalidUriParts>() {
            "invalid_uri"
        } else if self.is::<header::InvalidHeaderName>() {
            "invalid_header_name"
        } else if self.is::<header::InvalidHeaderValue>() {
            "invalid_header_value"
        } else if self.is::<header::MaxSizeReached>() {
            "too_many_headers"
        } else {
            "unknown"
        })
    }
}

#[cfg(test)]
mod tests {
    use super::StatusCode;
    use crate::{
        Context,
        policy::Inherit,
        render::{Projected, project},
        scalar::Scalar,
    };

    #[test]
    fn status_keeps_its_width_before_tracing_widens_it() {
        assert!(matches!(
            project::<_, Inherit>(&Context::strict(), &StatusCode::UNAUTHORIZED),
            Projected::Scalar(Scalar::U16(401))
        ));
    }
}
