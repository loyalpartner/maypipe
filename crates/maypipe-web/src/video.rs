//! 把画面交给编码服务压成 H.264。
//!
//! 编码要用显卡和不少系统库，所以是单独的程序，用 Unix socket 连接，每条连接压一路视频：
//! 先发宽和高（都是偶数），之后每发一帧 NV12（BT.709，亮度 16–235）就收到一帧 H.264，
//! 前面带 4 字节长度。整数都是小端。第一帧是关键帧，之后的最多依赖前一帧。

use std::{io, path::Path, time::Duration};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    time::timeout,
};
use yuv::{BufferStoreMut, YuvBiPlanarImageMut, YuvConversionMode, YuvRange, YuvStandardMatrix};

/// 等待期间这条连接的其他数据也停着，不能太久。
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
