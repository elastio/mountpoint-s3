mod error;

use nix::sys::ioctl::ioctl_num_type;
use nix::{ioctl_read, ioctl_write_buf, request_code_read, request_code_write};

pub struct S3ObjectVersionBuffer {
    pub data: [u8; 64],
}

impl TryFrom<&str> for S3ObjectVersionBuffer {
    type Error = error::Error;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        let mut buffer = S3ObjectVersionBuffer { data: [0; 64] };

        if value.len() > buffer.data.len() {
            return Err(error::Error::VersionIdTooLong {
                max: buffer.data.len(),
                provided: value.len(),
            });
        }

        let bytes = value.as_bytes();
        let len = bytes.len().min(buffer.data.len());
        buffer.data[..len].copy_from_slice(&bytes[..len]);
        Ok(buffer)
    }
}

const MOUNT_S3_IOC_MAGIC: u8 = b'm';

/// IOCTL to set the S3 object version ID for an inode. Once set,
/// this version id will be used for all S3 operations on the inode.
pub const MOUNT_S3_IOC_TYPE_SET_VERSION: ioctl_num_type =
    request_code_write!(MOUNT_S3_IOC_MAGIC, 0, size_of::<S3ObjectVersionBuffer>());
ioctl_write_buf!(
    ioctl_mount_s3_set_inode_version,
    MOUNT_S3_IOC_MAGIC,
    0,
    S3ObjectVersionBuffer
);

/// IOCTL that tells whether a read of the inode failed since the last call of this IOCTL, and
/// forgets that failure. It writes `1` if a read failed, `0` otherwise. A reader that ignores the
/// errors of its reads, such as a scanner, can use it to learn that it read only a part of the
/// object, for example because the object changed in S3 while it read the object.
pub const MOUNT_S3_IOC_TYPE_TAKE_READ_FAILURE: ioctl_num_type =
    request_code_read!(MOUNT_S3_IOC_MAGIC, 1, size_of::<u32>());
ioctl_read!(ioctl_mount_s3_take_read_failure, MOUNT_S3_IOC_MAGIC, 1, u32);
