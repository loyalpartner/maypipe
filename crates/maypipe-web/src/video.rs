//! Has an encoding service compress pictures into H.264.
//!
//! Encoding needs the GPU and many system libraries, so it is a separate program reached over a
//! Unix socket, with one video stream per connection: first send the width and height (both even),
//! then for every NV12 frame sent (BT.709, luma 16–235) one H.264 frame comes back, preceded by its
//! 4-byte length. All integers are little-endian. The first frame is a key frame; later ones depend
//! on at most the previous frame.

use std::{io, path::Path, time::Duration};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    time::timeout,
};
use yuv::{BufferStoreMut, YuvBiPlanarImageMut, YuvConversionMode, YuvRange, YuvStandardMatrix};

/// Everything else on this connection stops while waiting, so it must not take long.
const TIMEOUT: Duration = Duration::from_secs(1);
const MAX_FRAME: usize = 64 << 20;

pub struct Encoder {
    stream: UnixStream,
    width: usize,
    height: usize,
    frame: Vec<u8>,
}

impl Encoder {
    pub async fn connect(path: &Path, width: usize, height: usize) -> io::Result<Self> {
        let mut stream = UnixStream::connect(path).await?;
        let (even_width, even_height) = (width.next_multiple_of(2), height.next_multiple_of(2));
        stream.write_u32_le(even_width as u32).await?;
        stream.write_u32_le(even_height as u32).await?;
        Ok(Self { stream, width, height, frame: vec![0; even_width * even_height * 3 / 2] })
    }

    pub async fn encode(&mut self, pixels: &[u8]) -> io::Result<Vec<u8>> {
        let stride = self.width.next_multiple_of(2);
        let (luma, chroma) = self.frame.split_at_mut(stride * self.height.next_multiple_of(2));
        let mut image = YuvBiPlanarImageMut {
            y_plane: BufferStoreMut::Borrowed(luma),
            y_stride: stride as u32,
            uv_plane: BufferStoreMut::Borrowed(chroma),
            uv_stride: stride as u32,
            width: self.width as u32,
            height: self.height as u32,
        };
        let (range, matrix) = (YuvRange::Limited, YuvStandardMatrix::Bt709);
        yuv::bgra_to_yuv_nv12(
            &mut image,
            pixels,
            self.width as u32 * 4,
            range,
            matrix,
            YuvConversionMode::Balanced,
        )
        .map_err(io::Error::other)?;
        timeout(TIMEOUT, async {
            self.stream.write_all(&self.frame).await?;
            let length = self.stream.read_u32_le().await? as usize;
            if length > MAX_FRAME {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let mut encoded = vec![0; length];
            self.stream.read_exact(&mut encoded).await?;
            Ok(encoded)
        })
        .await?
    }
}
