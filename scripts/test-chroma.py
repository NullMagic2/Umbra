"""Run Rust integration tests against an isolated real ChromaDB and deterministic mock embeddings."""
import http.server, json, os, pathlib, shutil, socket, subprocess, tempfile, threading, time, urllib.request

def port():
    with socket.socket() as s:
        s.bind(("127.0.0.1",0))
        return s.getsockname()[1]
class Embeddings(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        data=json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        vectors=[{"index":i,"embedding":([0.0,1.0,0.0] if "weather forecast" in text else [1.0,0.0,0.0])} for i,text in enumerate(data["input"])]
        encoded=json.dumps({"data":vectors}).encode()
        self.send_response(200); self.send_header("Content-Type","application/json");self.send_header("Content-Length",str(len(encoded)));self.end_headers();self.wfile.write(encoded)
    def log_message(self,*args): pass

if __name__=="__main__":
    root=pathlib.Path(__file__).resolve().parents[1]
    cp=port();ep=port()
    embedding=http.server.ThreadingHTTPServer(("127.0.0.1",ep),Embeddings)
    threading.Thread(target=embedding.serve_forever,daemon=True).start()
    with tempfile.TemporaryDirectory(prefix="umbra-chroma-test-") as tmp:
        with open(root/"chroma-test-server.log","w",encoding="utf-8") as log:
            server=subprocess.Popen([shutil.which("chroma"),"run","--path",tmp,"--host","127.0.0.1","--port",str(cp)],stdout=log,stderr=log,creationflags=getattr(subprocess,"CREATE_NO_WINDOW",0))
            try:
                for _ in range(100):
                    try:
                        urllib.request.urlopen(f"http://127.0.0.1:{cp}/api/v2/heartbeat",timeout=1);break
                    except Exception:
                        if server.poll() is not None: raise RuntimeError("Chroma exited; see chroma-test-server.log")
                        time.sleep(.2)
                env=os.environ.copy();env["UMBRA_TEST_CHROMA"]=f"http://127.0.0.1:{cp}";env["UMBRA_TEST_EMBEDDINGS"]=f"http://127.0.0.1:{ep}/v1"
                command=([env["UMBRA_TEST_BINARY"],"chroma_index_query_update_disable_and_wipe","--ignored","--nocapture"] if env.get("UMBRA_TEST_BINARY") else ["cargo","test","chroma_index_query_update_disable_and_wipe","--","--ignored","--nocapture"])
                result=subprocess.run(command,cwd=root,env=env)
            finally:
                server.terminate();server.wait(timeout=15);embedding.shutdown()
    raise SystemExit(result.returncode)
