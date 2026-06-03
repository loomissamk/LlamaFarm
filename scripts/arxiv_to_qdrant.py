#!/usr/bin/env python3
"""
Ingest ArXiv papers from MongoDB → Qdrant for LlamaFarm semantic search.

Run when on LAN (requires 192.168.1.154 MongoDB):
  python3 scripts/arxiv_to_qdrant.py

~3.5M papers, estimated 2-4 hours on RTX 4070 (nomic-embed-text via Ollama).
Progress is checkpointed — safe to kill and resume.
"""
import sys, time, json, argparse
from pathlib import Path

try:
    from pymongo import MongoClient
    from qdrant_client import QdrantClient
    from qdrant_client.models import (
        VectorParams, Distance, PointStruct, UpdateStatus
    )
    import requests
except ImportError:
    print("pip install pymongo qdrant-client requests")
    sys.exit(1)

MONGO_URI     = "mongodb://localhost:27017"
MONGO_DB      = "ArXivDB"
MONGO_COL     = "Papers"
QDRANT_URL    = "http://localhost:6333"
COLLECTION    = "arxiv_papers"
OLLAMA_URL    = "http://localhost:11434"
EMBED_MODEL   = "nomic-embed-text"
EMBED_DIM     = 768
BATCH_SIZE    = 64
CHECKPOINT    = Path("~/.llamafarm/arxiv_ingest_checkpoint.json").expanduser()

def embed_batch(texts: list[str]) -> list[list[float]]:
    resp = requests.post(f"{OLLAMA_URL}/api/embed",
        json={"model": EMBED_MODEL, "input": texts}, timeout=120)
    resp.raise_for_status()
    return resp.json()["embeddings"]

def load_checkpoint() -> int:
    if CHECKPOINT.exists():
        return json.loads(CHECKPOINT.read_text()).get("last_id", 0)
    return 0

def save_checkpoint(last_id: int):
    CHECKPOINT.write_text(json.dumps({"last_id": last_id}))

def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--limit", type=int, default=0, help="Max papers (0=all)")
    parser.add_argument("--reset", action="store_true", help="Reset checkpoint")
    args = parser.parse_args()

    if args.reset and CHECKPOINT.exists():
        CHECKPOINT.unlink()
        print("Checkpoint reset")

    print(f"Connecting to MongoDB {MONGO_URI}...")
    mongo = MongoClient(MONGO_URI, serverSelectionTimeoutMS=5000)
    col = mongo[MONGO_DB][MONGO_COL]
    total = col.estimated_document_count()
    print(f"Papers in MongoDB: {total:,}")

    print(f"Connecting to Qdrant {QDRANT_URL}...")
    qdrant = QdrantClient(url=QDRANT_URL)

    existing = {c.name for c in qdrant.get_collections().collections}
    if COLLECTION not in existing:
        print(f"Creating collection '{COLLECTION}' (dim={EMBED_DIM})...")
        qdrant.create_collection(COLLECTION,
            vectors_config=VectorParams(size=EMBED_DIM, distance=Distance.COSINE))
    else:
        count = qdrant.get_collection(COLLECTION).vectors_count
        print(f"Collection exists with {count:,} vectors")

    checkpoint = load_checkpoint()
    print(f"Resuming from MongoDB _id > {checkpoint}" if checkpoint else "Starting fresh")

    query = {"_id": {"$gt": checkpoint}} if checkpoint else {}
    cursor = col.find(query, {
        "title": 1, "abstract": 1, "categories": 1,
        "arxiv_id": 1, "authors": 1, "published": 1
    }).batch_size(BATCH_SIZE)

    batch, ids_in_batch, processed = [], [], 0
    t0 = time.time()

    for doc in cursor:
        title    = doc.get("title", "")
        abstract = doc.get("abstract", "")
        if not title and not abstract:
            continue

        text = f"{title}\n\n{abstract}"[:2000]
        batch.append(text)
        ids_in_batch.append(doc)

        if len(batch) >= BATCH_SIZE:
            try:
                vecs = embed_batch(batch)
                points = []
                for i, (vec, d) in enumerate(zip(vecs, ids_in_batch)):
                    points.append(PointStruct(
                        id=abs(hash(str(d["_id"]))) % (2**63),
                        vector=vec,
                        payload={
                            "arxiv_id":   d.get("arxiv_id", str(d["_id"])),
                            "title":      d.get("title", ""),
                            "abstract":   (d.get("abstract") or "")[:500],
                            "categories": d.get("categories", []),
                            "authors":    (d.get("authors") or [])[:3],
                            "published":  str(d.get("published", "")),
                        }
                    ))
                qdrant.upsert(collection_name=COLLECTION, points=points)
                last_id = ids_in_batch[-1]["_id"]
                save_checkpoint(last_id)
                processed += len(batch)
                elapsed = time.time() - t0
                rate = processed / elapsed
                remaining = (total - processed) / rate if rate > 0 else 0
                print(f"\r{processed:>8,} / {total:,} | {rate:.0f} docs/s | ETA {remaining/3600:.1f}h", end="", flush=True)
            except Exception as e:
                print(f"\nBatch error: {e} — retrying in 5s")
                time.sleep(5)
                continue
            batch, ids_in_batch = [], []

        if args.limit and processed >= args.limit:
            break

    # Final partial batch
    if batch:
        vecs = embed_batch(batch)
        points = [PointStruct(
            id=abs(hash(str(d["_id"]))) % (2**63),
            vector=vec,
            payload={"arxiv_id": d.get("arxiv_id",""), "title": d.get("title",""),
                     "abstract": (d.get("abstract") or "")[:500],
                     "categories": d.get("categories",[])})
            for vec, d in zip(vecs, ids_in_batch)]
        qdrant.upsert(collection_name=COLLECTION, points=points)
        processed += len(batch)

    print(f"\n\nDone! {processed:,} papers ingested into Qdrant.")
    print(f"Run LlamaFarm and try: search arxiv for papers about transformer attention")

if __name__ == "__main__":
    main()
