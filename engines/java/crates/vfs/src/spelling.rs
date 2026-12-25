//! 同一个文件的几种大小写写法。
//!
//! macOS 和 Windows 的文件系统默认不区分大小写：目录 `Tools` 改名成 `tools` 之后，编辑器里还开着的
//! 旧路径照样读得到，但它和新路径是同一个文件。

use std::path::Path;

/// `path` 的最后 `depth` 段里，有几段和磁盘上的名字只差大小写。读不到的路径为 0。
pub fn misspelled_components(path: &Path, depth: usize) -> usize {
    let Ok(real) = std::fs::canonicalize(path) else {
        return 0;
    };
    let mut count = 0;
    for (written, real) in path.ancestors().zip(real.ancestors()).take(depth) {
        let (Some(name), Some(real_name)) = (written.file_name(), real.file_name()) else {
            break;
        };
        if name == real_name {
            continue;
        }
        // 名字完全不同的是符号链接（或 Windows 的短文件名），再往上两边对不齐了。只差大小写的也可能是链接：
        // 目录里真有这个名字就不算写错
        if fold(name.as_ref()) != fold(real_name.as_ref())
            || written.parent().is_some_and(|dir| {
                std::fs::read_dir(dir)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .any(|entry| entry.file_name() == name)
            })
        {
            break;
        }
        count += 1;
    }
    count
}

pub(crate) fn fold(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}
