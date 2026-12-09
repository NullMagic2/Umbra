"""Local archive operations. No shell invocation; extract only regular files/directories."""
import bz2, gzip, io, json, lzma, os, pathlib, shutil, stat, sys, tarfile, tempfile, zipfile
LIMIT = 1024 * 1024 * 1024
COUNT = 10000


def safe_name(name):
    if not name or '\\' in name or '\x00' in name:
        raise ValueError('Unsafe archive entry name')
    p = pathlib.PurePosixPath(name)
    if p.is_absolute() or '..' in p.parts or (p.parts and ':' in p.parts[0]):
        raise ValueError('Unsafe archive entry path: ' + name[:200])
    return p


class Archive:
    def __init__(self, path):
        self.path = path
        self.stream = None
        if zipfile.is_zipfile(path):
            self.kind = 'zip'
            self.stream = zipfile.ZipFile(path)
            self.entries = [(x.filename, x.file_size, 'directory' if x.is_dir() else
                'symlink' if stat.S_ISLNK(x.external_attr >> 16) else 'file', x) for x in self.stream.infolist()]
        elif tarfile.is_tarfile(path):
            self.kind = 'tar'
            self.stream = tarfile.open(path, 'r:*')
            self.entries = []
            for x in self.stream:
                self.entries.append((x.name, x.size, 'directory' if x.isdir() else 'file' if x.isfile() else 'special', x))
                if len(self.entries) > COUNT:
                    raise ValueError('Archive exceeds the 10000 entry limit')
        else:
            suffix = pathlib.Path(path).suffix.lower()
            self.kind = {'.gz':'gzip', '.bz2':'bzip2', '.xz':'xz'}.get(suffix)
            if self.kind is None:
                raise ValueError('Supported formats: ZIP, TAR, TAR.GZ/BZ2/XZ, GZ, BZ2 and XZ')
            self.entries = [(pathlib.Path(path).stem, None, 'file', None)]
        if len(self.entries) > COUNT:
            raise ValueError('Archive exceeds the 10000 entry limit')

    def close(self):
        if self.stream:
            self.stream.close()

    def open(self, entry):
        if self.kind == 'zip': return self.stream.open(entry[3])
        if self.kind == 'tar': return self.stream.extractfile(entry[3])
        return {'gzip':gzip.open, 'bzip2':bz2.open, 'xz':lzma.open}[self.kind](self.path, 'rb')


def copy_bounded(source, target, budget):
    copied = 0
    while True:
        block = source.read(min(1024 * 1024, budget - copied + 1))
        if not block: return copied
        copied += len(block)
        if copied > budget: raise ValueError('Uncompressed data exceeds the 1 GiB operation limit')
        target.write(block)


def inspect(a):
    archive = Archive(a['path'])
    try:
        if 'member_index' in a:
            n = int(a['member_index'])
            if n < 1 or n > len(archive.entries): raise ValueError('Invalid member_index; list archive first')
            entry = archive.entries[n-1]
            if entry[2] != 'file': raise ValueError('Only regular file members can be previewed')
            start = max(1, int(a.get('start_line', 1)))
            end = min(int(a.get('end_line', start + 119)), start + 119)
            if end < start: raise ValueError('end_line must be at least start_line')
            # Bounded preview; do not decompress an entire large member just to show a fragment.
            with archive.open(entry) as source:
                raw = source.read(1024 * 1024 + 1)
            limited = len(raw) > 1024 * 1024
            raw = raw[:1024 * 1024]
            if b'\x00' in raw: raise ValueError('Member is binary; extract it for binary tooling')
            text = raw.decode('utf-8', errors='replace')
            lines = text.splitlines()
            content = '\n'.join(f'{i+1}: {line}' for i,line in enumerate(lines) if start <= i+1 <= end)
            clipped = len(content) > 16000
            return dict(ok=True, format=archive.kind, path=a['path'], member=entry[0], member_index=n,
                content=content[:16000], start_line=start, end_line=min(end,len(lines)),
                truncated=limited or clipped or end < len(lines), preview_byte_limit=1024*1024)
        page = max(1, int(a.get('page', 1)))
        offset = (page-1)*100
        members = [dict(member_index=i+1, name=e[0][:1024], size=e[1], kind=e[2])
            for i,e in enumerate(archive.entries) if offset <= i < offset+100]
        return dict(ok=True, format=archive.kind, path=a['path'], members=members, total_entries=len(archive.entries),
            page=page, next_page=page+1 if offset+100 < len(archive.entries) else None,
            hint='Preview a regular member with inspect_archive(member_index). Extract to a new directory with extract_archive.')
    finally: archive.close()


def extract(a):
    dest = pathlib.Path(a['destination'])
    if os.path.lexists(dest): raise ValueError('Destination exists; choose a new directory (overwriting is refused)')
    if not dest.parent.is_dir(): raise ValueError('Destination parent must exist')
    archive = Archive(a['path'])
    stage = None
    try:
        total = sum(e[1] or 0 for e in archive.entries)
        if total > LIMIT: raise ValueError('Uncompressed data exceeds the 1 GiB operation limit')
        for name,size,kind,_ in archive.entries:
            safe_name(name)
            if kind not in ('file','directory'): raise ValueError('Links and special entries cannot be extracted: '+name[:200])
        stage = pathlib.Path(tempfile.mkdtemp(prefix='.umbra-extract-',dir=dest.parent))
        remaining = LIMIT
        for entry in archive.entries:
            name,size,kind,_ = entry
            relative = safe_name(name)
            if str(relative) == '.':
                if kind == 'directory': continue
                raise ValueError('Invalid root file entry')
            target = stage.joinpath(*relative.parts)
            if kind == 'directory': target.mkdir(parents=True, exist_ok=True)
            else:
                target.parent.mkdir(parents=True,exist_ok=True)
                with archive.open(entry) as source, target.open('xb') as output:
                    remaining -= copy_bounded(source,output,remaining)
        # Reserve destination with mkdir: never replace a directory created concurrently.
        dest.mkdir()
        try:
            for child in stage.iterdir(): shutil.move(str(child), str(dest / child.name))
        except Exception:
            shutil.rmtree(dest)
            raise
        shutil.rmtree(stage)
        stage = None
        return dict(ok=True,path=a['path'],destination=str(dest),entries=len(archive.entries),bytes=LIMIT-remaining,
            hint='Use list_directory on destination; codegraph_open_file indexes extracted source on demand.')
    finally:
        archive.close()
        if stage is not None: shutil.rmtree(stage,ignore_errors=True)


def create(a):
    dest = pathlib.Path(a['destination'])
    if os.path.lexists(dest): raise ValueError('Destination exists; overwriting is refused')
    if not dest.parent.is_dir(): raise ValueError('Destination parent must exist')
    source = pathlib.Path(a['path'])
    if source.is_symlink(): raise ValueError('Archive source must not be a symlink')
    if not source.exists(): raise ValueError('Archive source does not exist')
    if source.is_dir() and dest.is_relative_to(source): raise ValueError('Destination must be outside the source directory')
    files = [source]
    if source.is_dir():
        for base,dirs,names in os.walk(source,followlinks=False):
            for name in dirs+names:
                p=pathlib.Path(base)/name
                if p.is_symlink(): raise ValueError('Symlinks are not included in new archives')
                if not (p.is_dir() or p.is_file()): raise ValueError('Special files are not supported')
                files.append(p)
                if len(files)>COUNT: raise ValueError('Source exceeds the 10000 entry limit')
    if sum(p.stat().st_size for p in files if p.is_file()) > LIMIT: raise ValueError('Source exceeds the 1 GiB operation limit')
    name = str(dest).lower()
    fd,tmp = tempfile.mkstemp(prefix='.umbra-create-',dir=dest.parent)
    os.close(fd)
    try:
        if name.endswith('.zip'):
            with zipfile.ZipFile(tmp,'w',compression=zipfile.ZIP_DEFLATED) as output:
                for p in files: output.write(p,arcname=str(p.relative_to(source.parent)))
        else:
            mode = next((mode for suffix,mode in [('.tar.gz','w:gz'),('.tgz','w:gz'),('.tar.bz2','w:bz2'),('.tbz2','w:bz2'),('.tar.xz','w:xz'),('.txz','w:xz'),('.tar','w')] if name.endswith(suffix)),None)
            if mode is None: raise ValueError('Create supports .zip, .tar, .tar.gz, .tar.bz2 and .tar.xz')
            with tarfile.open(tmp,mode) as output:
                for p in files: output.add(p,arcname=str(p.relative_to(source.parent)),recursive=False)
        # Hard-link publication is atomic and refuses existing destinations.
        os.link(tmp,dest)
        return dict(ok=True,path=str(source),destination=str(dest),entries=len(files),bytes=dest.stat().st_size)
    finally:
        os.unlink(tmp)


def main(a):
    if a['operation']=='inspect_archive': return inspect(a)
    if a['operation']=='extract_archive': return extract(a)
    if a['operation']=='create_archive': return create(a)
    raise ValueError('Unknown archive operation')

if __name__ == '__main__':
    try:
        print(json.dumps(main(json.load(sys.stdin)), ensure_ascii=False))
    except Exception as exc:
        print(json.dumps(dict(ok=False,error=str(exc))))
