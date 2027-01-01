# Nostr + Post = Nost

Only write and save on Neovim (or Vim). You can post an event to Nostr!

## Preparation

Start nostr-client-backend with its own `relays.txt`. Nost signs kind 1 events
locally and sends the signed JSON to `http://127.0.0.1:3000/events`.
The signing key stays in Nost. Nost ignores any existing `config/relays.txt`.

```sh
nvim config/nsec.txt # Input nsec1...
chmod 600 config/nsec.txt
RUST_LOG=info cargo run --locked
```

To change the endpoint, set `NOST_BACKEND_URL` or pass
`--backend-url http://backend:3000/events`. The command-line option takes precedence.

In another terminal, edit `data/content.txt` and save with `:w`.
Nost handles both direct writes (CLOSE_WRITE) and atomic replacements (MOVED_TO).
Use a regular UTF-8 file of at most 1 MiB. Symlinks are rejected.
Nost trims surrounding whitespace before comparing and posting, and skips
empty notes. It reads the last confirmed note from `.content-before.txt`
at startup and replaces that file atomically after successful posts.
If saving history fails, duplicate suppression lasts only until restart.
Backend response bodies are limited to 1 MiB.
It records the last successful post only when the backend confirms at least
one relay accepted the event. Save again to retry after an error.
A timeout leaves delivery uncertain, so a retry may create a duplicate.

## Docker on Linux

For a backend listening on the host's loopback interface, use host networking.

```sh
docker build -t nost:local .
docker container run -d --name nost --restart=always --network=host \
-v "$PWD/config:/workspace/config:ro" \
-v "$PWD/data:/workspace/data" \
-u "$UID" \
-e RUST_LOG=info \
nost:local
```

## My Vim script example

```vim
function! s:nost()
  if expand("%:p") != "/path/to/data/content.txt"
    return
  endif
  w
  sleep 1
  goto 1
  d 9999
  redraw
endfunction
nnoremap <silent> sn :call <SID>nost()<CR>
```

Lua version:

```lua
local function nost()
	if vim.fn.expand("%:p") ~= "/path/to/data/content.txt" then
		return
	end
	vim.cmd("w")
	vim.cmd("sleep 1")
	vim.cmd("goto 1")
	vim.cmd("d 9999")
	vim.cmd("redraw")
end
vim.keymap.set("n", "sn", nost, { silent = true })
```

## Log viewer

```sh
docker logs -f nost
```

## Development

Install Rust https://rustup.rs/

```sh
cargo build
```

## License

This project is licensed under the [GNU Affero General Public License v3.0](https://www.gnu.org/licenses/agpl-3.0.html) – see the [LICENSE](./LICENSE.txt) file for details.
