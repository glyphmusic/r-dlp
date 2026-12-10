# r-dlp 0.3.1 - Concurrent serve

- `r-dlp serve` now runs requests concurrently (async, tagged by `req_id`) and supports cancelling a running request, so one slow lookup no longer blocks the others.
- Prints a ready line with version and capabilities on start, and errors carry stable `GX-RDLP-NNN` codes.
- Smaller, leaner build: no python3 in the Docker image.
