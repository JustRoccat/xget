
pub mod ftp;
pub mod http;
pub mod ipfs;
pub mod metalink;
pub mod req;
pub mod s3;
pub mod sftp;
pub mod torrent;
pub mod webdav;

pub use ftp::FtpInput;
pub use http::HttpInput;
pub use ipfs::IpfsInput;
pub use metalink::MetalinkInput;
pub use req::ReqInput;
pub use s3::S3Input;
pub use sftp::SftpInput;
pub use torrent::TorrentInput;
pub use webdav::WebdavInput;
