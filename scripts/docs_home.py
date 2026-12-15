"""MkDocs hook: the website's home page is the README, kept in one place outside docs/."""

from pathlib import Path

from mkdocs.structure.files import File


def on_files(files, config):
    readme = Path(config["config_file_path"]).parent / "README.md"
    # (the README's links into docs/ start at the repository root)
    home = readme.read_text(encoding="utf-8").replace("](docs/", "](")
    files.append(File.generated(config, "index.md", content=home))
    return files
