use std::path::Path;

use rediff_core::{Splitter, config::RediffConfig};
use tokio::{fs::File, io::AsyncReadExt};

#[tokio::main]
pub async fn main() {
    let path = Path::new("/home/s3rius/.config/rediff/config.toml");
    let mut a = File::open(&path).await.unwrap();
    let mut contents = String::new();
    a.read_to_string(&mut contents).await.unwrap();
    let conf = toml::de::from_str::<RediffConfig>(&contents).unwrap();
    let mut splitter = Splitter::new(&Path::new("/tmp/shit-tmp1/").to_path_buf(), conf);
    splitter
        .split(Some("209cb675"), "caf05209", 3, None)
        .await
        .unwrap();
}
