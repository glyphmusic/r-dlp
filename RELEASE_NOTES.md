# r-dlp 0.2.4 - Glyph error codes in every answer

- Every error answer in `r-dlp serve` now includes a stable `code` field (`GX-RDLP-NNN`), and the CLI prints the code next to the message, so the app and the companion can show the same short code the docs explain.
- The new `error_code()` helper maps resolver, network, JSON and argument failures to their code.
