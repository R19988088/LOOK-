fn main() {
    // exe 文件本身也带上图标：资源管理器、开始菜单、任务栏固定项都用这一份
    #[cfg(target_os = "windows")]
    {
        println!("cargo:rerun-if-changed=assets/icon.ico");
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        res.set("ProductName", "Pic+");
        res.set("FileDescription", "Pic+ image & comic viewer");
        if let Err(e) = res.compile() {
            // 图标只是外观，编译失败也别把整个构建拦下来
            println!("cargo:warning=图标资源编译失败: {e}");
        }
    }
}
