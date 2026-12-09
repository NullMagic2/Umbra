"""Repair Studio's forced CLS pooling. Run with --studio-root PATH, then restart Studio.
Uses GGUF model metadata, not model-name rules. Backups are never overwritten.
"""
import argparse, ast
from pathlib import Path

def repair(root):
    backend=root/'backend/core/rag'
    changes=[]
    for name,old,new in [
        ('embed_llama_server.py','            "--pooling",\n            "cls",\n','            # Pooling comes from the GGUF metadata (CLS, mean, last, etc.).\n'),
        ('embeddings.py','            gguf_repo = config.effective_gguf_repo_for_embedding_model(name),\n        )','            gguf_repo = config.effective_gguf_repo_for_embedding_model(name),\n        ) + ":pooling=model-default-v1"'),
    ]:
        path=backend/name
        source=path.read_text(encoding='utf-8')
        if new in source:
            print(name+': already repaired');continue
        if source.count(old)!=1: raise RuntimeError(name+': unsupported source revision; no automatic edit')
        updated=source.replace(old,new,1);ast.parse(updated)
        changes.append((path,source,updated))
    for path,source,updated in changes:
        backup=path.with_name(path.name+'.umbra-before-model-pooling.bak')
        if not backup.exists(): backup.write_text(source,encoding='utf-8')
        path.write_text(updated,encoding='utf-8')
        print(path.name+': repaired; original backed up')

if __name__=='__main__':
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--studio-root',type=Path,required=True)
    repair(parser.parse_args().studio_root)
