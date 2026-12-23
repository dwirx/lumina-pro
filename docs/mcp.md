# MCP — mengendalikan Lumina Pro

`lumina-pro --mcp` adalah server [Model Context Protocol](https://modelcontextprotocol.io) di stdin/stdout. Agent memanggil tool; Lumina menjalankan perintah CLI yang sama. Server ini tidak menghapus file.

## Menjalankan

```powershell
lumina-pro.exe --mcp
```

Satu pesan JSON per baris. Jawaban juga satu baris JSON. Jangan tulis log ke stdout.

Contoh Hermes (`config.yaml`):

```yaml
mcp_servers:
  lumina-pro:
    command: lumina-pro
    args: ["--mcp"]
```

`--mcp` tidak boleh digabung dengan flag lain.

## Tool

| Tool | Fungsi | Argumen |
| --- | --- | --- |
| `status` | Layar dan audio aktif | — |
| `get_brightness` | Baca kecerahan | `monitor` opsional (indeks atau id, misalnya `0`, `wmi-0`) |
| `set_brightness` | Atur kecerahan | `percent` 0–100, `monitor` opsional |
| `get_volume` | Baca volume, mute, nama device | — |
| `set_volume` | Atur volume master | `percent` 0–100 |
| `set_mute` | Mute / unmute / toggle | `action`: `mute`, `unmute`, atau `toggle` |
| `list_drives` | Drive tetap dan sisa ruang | — |
| `scan_cleanup` | Pindai kategori bersih | tidak menghapus apa pun |
| `open_tab` | Buka atau fokuskan jendela Lumina | `tab`, lihat daftar di bawah |

Tab: `controls`, `clean`, `system-cleanup`, `project-purge`, `apps`, `startup`, `optimize`, `analyze`, `status`, `charging`, `network`, `network:applications`, `storage`.

Yang sengaja tidak ada: `--clean-run`, `--clean-all`, dan analisis folder. Itu menghapus atau memindai disk besar; pakai CLI biasa kalau memang diperlukan.

## Contoh

Inisialisasi:

```json
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{}}}
```

Set kecerahan monitor 0 ke 40%:

```json
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"set_brightness","arguments":{"percent":40,"monitor":"0"}}}
```

Jawaban sukses berisi `content[0].text`. Kalau tool gagal, `isError` bernilai `true` dan teksnya menjelaskan alasannya.
