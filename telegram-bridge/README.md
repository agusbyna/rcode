# rcode-telegram-bridge

Chat dari Telegram -> sesi persisten `rcode --json` di komputer ini ->
balasan ke Telegram. Satu proses rcode per chat; riwayat hidup di memori
sesi, dan diputar ulang sekali dari `state.json` bila bridge/sesi restart.

- Bot token TIDAK disimpan di sini. Bridge memakai kredensial Secure Vault
  `custom.telegram-rcode` lewat surrogate `hsurr:*` (di-swap Sentinel hanya
  untuk egress ke api.telegram.org). Untuk pemakaian di luar Muse,
  isi `plain_token` di config.
- Hanya `allowed_user_ids` di `config.json` yang dilayani, hanya chat privat.
- Default workspace `~/workspace/rcode`, model + fallback dari config,
  tool mutating auto-disetujui — ubah lewat `/ask` di Telegram
  (approval interaktif ya/tidak).
- Perintah: `/help /new /status /cd /model /auto /ask /kirim`.
  `/kirim <nama-file>` mengirim file dari workspace sebagai dokumen
  (maks 20 MB); pesan "kirim/download ... namafile.ext" juga langsung
  mengirim filenya tanpa lewat model.
- Command rcode lain diteruskan ke sesi: `/compact /diff /cost /models
  /mcp /init /review`.

Salin `config.example.json` menjadi `config.json`, isi `allowed_user_ids`
(ID Telegram kamu) dan sesuaikan model/workspace. Jalankan: `./start.sh`
(tmux session `rcode-telegram`, log `bridge.log`).
Stop: `tmux kill-session -t rcode-telegram`.

Satu token bot = satu poller. Buat bot baru via @BotFather; jangan pakai
token yang sama dengan poller lain (409 Conflict).
