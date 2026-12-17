# Git input cache

When several jobs select the same Git blob, ZipCI can extract it once and
reuse its bytes in memory. Concurrent readers share the first successful
extraction. Every job still receives its own selected paths, permissions and
file contents. Dependency artifacts and guest transfers follow the usual
protocol.

The cache lives in the process running the pipeline and expires when that run
ends. It considers repeated blobs of at least 64 KiB, preferring those selected
most often. ZipCI allocates payload memory on demand. A run served entirely
from cached job results skips blob extraction and indexing.

Set `ZIPCI_BLOB_CACHE_MIB` on the process running the pipeline to change the
640 MiB payload limit. Valid values are 0 through 1024. Use 0 to disable reuse.
Budget separately for concurrent pipelines, other process memory and VM RAM.

Set `ZIPCI_BLOB_CACHE_STATS=1` to print a summary to stderr. `retained_bytes`
counts payload held in memory. `avoided_reads` and `avoided_bytes` count Git
extractions served from that memory. To measure elapsed time, compare the same
revision and pipeline with separate empty result caches and the same worker
capacity. The volume of files delivered to guests stays the same.
