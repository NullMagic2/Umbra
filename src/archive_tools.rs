//! Archive tools use Python's standard library, isolated from shell expansion.
use crate::tools::{authorize_path, resolve_tool_path, AppToolRequest, ToolOutput};
use serde_json::{json, Value};
use std::{fs, io::{Read, Write}, path::Path, process::{Command, Stdio}, sync::atomic::{AtomicBool, Ordering}, time::{Duration, Instant}};

pub fn is_archive_path(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
    [".zip", ".tar", ".gz", ".tgz", ".bz2", ".tbz2", ".xz", ".txz", ".7z", ".rar"].iter().any(|ext| name.ends_with(ext))
}
pub fn file_kind(path: &Path) -> &'static str {
    if path.is_dir() { "directory" }
    else if is_archive_path(path) { "archive" }
    else if crate::codegraph_service::CodeGraphService::supports_path(path) { "code" }
    else { "file" }
}
pub fn tool_definitions() -> Vec<Value> {
    let mut result=Vec::new();
    for (name,description,extra,required) in [
        ("inspect_archive","List ZIP/TAR/GZ/BZ2/XZ archive members (100 per page) or preview a numbered regular text member without extracting. Never execute archive contents.", json!({"page":{"type":"integer","minimum":1},"member_index":{"type":"integer","minimum":1},"start_line":{"type":"integer","minimum":1},"end_line":{"type":"integer","minimum":1}}), vec!["path"]),
        ("extract_archive","Extract ZIP/TAR/GZ/BZ2/XZ to a NEW directory. Refuses overwrites, traversal, links and special entries; limited to 10000 entries and 1 GiB. Request project-scoped access for external destinations.", json!({"destination":{"type":"string","description":"Exact new destination directory; parent must exist. Relative to opened project."}}),vec!["path","destination"]),
        ("create_archive","Create .zip, .tar, .tar.gz, .tar.bz2 or .tar.xz from a file or directory. Destination must be new and outside source. Does not remove source files.", json!({"destination":{"type":"string","description":"New archive path; parent must exist."},"directory_id":{"type":"string","description":"Known directory ID for archiving a directory, instead of path."}}),vec!["path","destination"]),
        ("delete_path","Delete a file, archive or directory (including contents). Default moves to Trash. Always shows the exact target for user confirmation, even in Automatic mode; permanent=true explicitly requests irreversible removal. Never substitute permanent deletion when Trash fails.", json!({"permanent":{"type":"boolean","default":false},"directory_id":{"type":"string","description":"Known directory ID instead of path when deleting a directory."}}),vec!["path"]),
    ] {
        let mut properties=extra;
        properties["path"]=json!({"type":"string","description":"Exact observed source or deletion target path, relative to opened project if not absolute."});
        let mut parameters=json!({"type":"object","properties":properties,"required":required,"additionalProperties":false});
        if name=="create_archive" || name=="delete_path" {
            parameters["required"]=if name=="create_archive" {json!(["destination"])} else {json!([])};
            parameters["oneOf"]=json!([{"required":["path"]},{"required":["directory_id"]}]);
        }
        result.push(json!({"type":"function","function":{"name":name,"description":description,"parameters":parameters}}));
    }
    result
}
fn error(message: impl Into<String>) -> ToolOutput { ToolOutput::text(json!({"ok":false,"error":message.into()}).to_string()) }
pub fn execute(name: &str, args: &Value, cwd: Option<&Path>, cancel: &AtomicBool,
    bridge: &mut dyn FnMut(AppToolRequest)->Result<ToolOutput,String>) -> ToolOutput {
    let Some(raw) = args["path"].as_str().filter(|s| !s.is_empty()) else { return error("A source path is required."); };
    let path=resolve_tool_path(raw,cwd);
    if name=="delete_path" { return delete(&path,args["permanent"]==true,cancel,bridge); }
    let mut args=args.clone();
    args["operation"]=json!(name); args["path"]=json!(path);
    if name!="inspect_archive" {
        let Some(destination)=args["destination"].as_str().filter(|s| !s.is_empty()) else { return error("A new destination is required."); };
        let destination=resolve_tool_path(destination,cwd);
        if let Err(out)=authorize_path(destination.clone(),name=="extract_archive","Create files with the AI archive tool.",bridge) { return out; }
        args["destination"]=json!(destination);
    }
    run_helper(&args,cancel)
}
fn run_helper(args: &Value, cancel: &AtomicBool)->ToolOutput {
    if cancel.load(Ordering::Relaxed) { return error("Archive operation cancelled."); }
    let mut child=match Command::new("python3").args(["-I","-c",include_str!("archive_helper.py")])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn() {
        Ok(child)=>child,Err(e)=>return error(format!("Could not start archive helper (python3 required): {e}")),
    };
    if let Some(mut input)=child.stdin.take() { let _=input.write_all(args.to_string().as_bytes()); }
    let stdout=child.stdout.take().unwrap();
    let reader=std::thread::spawn(move || { let mut data=Vec::new();let _=stdout.take(256*1024).read_to_end(&mut data);data });
    let start=Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_))=>break,
            Ok(None)=>{},
            Err(e)=>{let _=child.kill();let _=child.wait();return error(e.to_string());}
        }
        if cancel.load(Ordering::Relaxed) || start.elapsed()>Duration::from_secs(120) {
            let _=child.kill();let _=child.wait();let _=reader.join();
            return error("Archive operation interrupted. Inspect destination for partial output before retrying.");
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    let data=reader.join().unwrap_or_default();
    match serde_json::from_slice::<Value>(&data) { Ok(value)=>ToolOutput::text(value.to_string()),Err(_)=>error("Archive helper did not return a valid result.") }
}
fn delete(path: &Path, permanent: bool, cancel: &AtomicBool,
    bridge: &mut dyn FnMut(AppToolRequest)->Result<ToolOutput,String>)->ToolOutput {
    // Resolve parents but preserve the final symlink: delete the link, never its target.
    let Some(name)=path.file_name() else { return error("Refusing to delete a filesystem root."); };
    let parent=match path.parent().and_then(|p| p.canonicalize().ok()) { Some(p)=>p,None=>return error("Deletion parent does not exist.") };
    let path=parent.join(name);
    let meta=match fs::symlink_metadata(&path) { Ok(meta)=>meta,Err(e)=>return error(e.to_string()) };
    let auth_path=if meta.file_type().is_symlink() { parent } else { path.clone() };
    if let Err(out)=authorize_path(auth_path,meta.is_dir() || meta.file_type().is_symlink(),"Delete this target with the AI file tool.",bridge) { return out; }
    let allowed=bridge(AppToolRequest::ConfirmDelete {path:path.clone(),permanent}).ok()
        .and_then(|out|serde_json::from_str::<Value>(&out.content).ok()).is_some_and(|v|v["allowed"]==true);
    if !allowed || cancel.load(Ordering::Relaxed) {
        return ToolOutput::text(json!({"ok":false,"status":"denied","path":path,"error":"Deletion was not confirmed. Nothing was deleted."}).to_string());
    }
    let now=match fs::symlink_metadata(&path) {Ok(now)=>now,Err(e)=>return error(e.to_string())};
    #[cfg(unix)] {
        use std::os::unix::fs::MetadataExt;
        if meta.dev()!=now.dev() || meta.ino()!=now.ino() { return error("Deletion target changed during confirmation; nothing was deleted."); }
    }
    let result=if permanent {
        if now.is_dir() && !now.file_type().is_symlink() { fs::remove_dir_all(&path) } else { fs::remove_file(&path) }
    } else {
        match Command::new("gio").arg("trash").arg("--").arg(&path).output() {
            Ok(out) if out.status.success()=>Ok(()),
            Ok(out)=>Err(std::io::Error::other(String::from_utf8_lossy(&out.stderr).into_owned())),
            Err(e)=>Err(e),
        }
    };
    match result { Ok(())=>ToolOutput::text(json!({"ok":true,"path":path,"permanent":permanent,"summary":if permanent {"Target permanently deleted."} else {"Target moved to Trash."}}).to_string()),Err(e)=>error(e.to_string()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn run(name:&str,args:Value,root:&Path)->Value {
        serde_json::from_str(&execute(name,&args,Some(root),&AtomicBool::new(false),&mut |request| {
            Ok(ToolOutput::text(match request { AppToolRequest::AuthorizePath{..}=>json!({"allowed":true}),_=>json!({"allowed":false}) }.to_string()))
        }).content).unwrap()
    }
    #[test]
    fn archives_roundtrip_preview_and_refuse_overwrite() {
        let dir=tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("source")).unwrap();fs::write(dir.path().join("source/a.txt"),"first\nsecond\n").unwrap();
        for suffix in ["zip","tar.gz","tar.bz2","tar.xz"] {
            let name=format!("bundle.{suffix}");
            assert_eq!(run("create_archive",json!({"path":"source","destination":name}),dir.path())["ok"],true);
            let listed=run("inspect_archive",json!({"path":name}),dir.path());assert_eq!(listed["ok"],true);
            let member=listed["members"].as_array().unwrap().iter().find(|m|m["kind"]=="file").unwrap()["member_index"].clone();
            let preview=run("inspect_archive",json!({"path":name,"member_index":member,"start_line":2,"end_line":2}),dir.path());
            assert_eq!(preview["content"],"2: second");
            let dest=format!("out-{suffix}");
            assert_eq!(run("extract_archive",json!({"path":name,"destination":dest}),dir.path())["ok"],true);
            assert_eq!(fs::read_to_string(dir.path().join(&dest).join("source/a.txt")).unwrap(),"first\nsecond\n");
            assert_eq!(run("extract_archive",json!({"path":name,"destination":dest}),dir.path())["ok"],false);
            assert_eq!(run("create_archive",json!({"path":"source","destination":name}),dir.path())["ok"],false);
        }
    }
    #[test]
    fn extraction_rejects_traversal_and_links_before_writing_destination() {
        let dir=tempfile::tempdir().unwrap();
        let script="import zipfile,tarfile,io,sys; p=sys.argv[1]; z=zipfile.ZipFile(p+'/bad.zip','w');z.writestr('../escaped','no');z.close(); t=tarfile.open(p+'/link.tar','w');i=tarfile.TarInfo('link');i.type=tarfile.SYMTYPE;i.linkname='../escaped';t.addfile(i);t.close()";
        assert!(Command::new("python3").args(["-c",script]).arg(dir.path()).status().unwrap().success());
        for source in ["bad.zip","link.tar"] {
            let out=run("extract_archive",json!({"path":source,"destination":"unpacked"}),dir.path());assert_eq!(out["ok"],false);
            assert!(!dir.path().join("unpacked").exists());assert!(!dir.path().join("escaped").exists());
        }
    }
    #[test]
    fn delete_requires_exact_target_confirmation_and_honors_denial() {
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("file.txt");fs::write(&path,"keep").unwrap();
        assert_eq!(run("delete_path",json!({"path":"file.txt","permanent":true}),dir.path())["ok"],false);assert!(path.exists());
        let mut confirmed=false;
        let out=execute("delete_path",&json!({"path":"file.txt","permanent":true}),Some(dir.path()),&AtomicBool::new(false),&mut |req|{
            if let AppToolRequest::ConfirmDelete{path:target,permanent}=req {assert_eq!(target,path);assert!(permanent);confirmed=true;}
            Ok(ToolOutput::text(json!({"allowed":true}).to_string()))
        });
        assert_eq!(serde_json::from_str::<Value>(&out.content).unwrap()["ok"],true);assert!(confirmed);assert!(!path.exists());
    }
    #[cfg(unix)]
    #[test]
    fn deleting_symlink_preserves_target() {
        let dir=tempfile::tempdir().unwrap();let target=dir.path().join("target");fs::write(&target,"keep").unwrap();std::os::unix::fs::symlink(&target,dir.path().join("link")).unwrap();
        let out=execute("delete_path",&json!({"path":"link","permanent":true}),Some(dir.path()),&AtomicBool::new(false),&mut |_|Ok(ToolOutput::text(json!({"allowed":true}).to_string())));
        assert_eq!(serde_json::from_str::<Value>(&out.content).unwrap()["ok"],true);assert!(target.exists());assert!(fs::symlink_metadata(dir.path().join("link")).is_err());
    }
}
