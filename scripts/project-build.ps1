# From file:docs/tinymist/book.typ to file:docs/tinymist/book.typ (pdf)
tinymist compile 'docs/tinymist/book.typ' --root '.' --format=pdf
# From file:docs/tinymist/ebook.typ to ebook-cover (svg)
tinymist compile 'docs/tinymist/ebook.typ' --root '.' --pages 1-1 --format=svg
# From file:docs/tinymist/ebook.typ to file:docs/tinymist/ebook.typ (pdf)
tinymist compile 'docs/tinymist/ebook.typ' --root '.' --format=pdf
