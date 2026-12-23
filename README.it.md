# AudioLink

Invia **tutto l'audio di sistema** da un PC Linux sorgente (senza casse collegate)
a un PC con le casse tramite un collegamento TCP autenticato.

Un solo binario Rust, due ruoli:

- **`recv`** sul PC con le casse: ascolta sull'indirizzo configurato (porta 47830), dopo autenticazione avvia `paplay`
  sul sink predefinito (la USB C-Media collegata alle casse).
- **`send`** sul PC sorgente: dopo autenticazione avvia `parec` sul monitor del sink predefinito
  (`auto_null.monitor`) e invia il PCM via TCP al ricevitore.

Formato audio fisso: **s16le, 48 kHz, 2 canali**, chunk da 1920 byte (10 ms). Latenza
end-to-end misurata sulla LAN: **~27 ms** tra i monitor delle due macchine (circa 21 ms
reali, correggendo ~4–5 ms di offset tra gli orologi), con jitter < 1 ms; prima
dell'ottimizzazione era ~150 ms. `recv` invia `AUTH_OK` solo dopo aver avviato `paplay`,
quindi non si forma arretrato all'avvio. Il volume si regola sulle casse del PC di destinazione
(es. `pactl set-sink-volume @DEFAULT_SINK@ 80%`).

L'interfaccia dell'app (help, prompt, log ed errori) è in **inglese**; questa guida è
disponibile anche in inglese in `README.md`.

## Requisiti audio

**Non serve una scheda audio fisica su entrambi i PC**: su ciascuna macchina basta che
PipeWire/PulseAudio sia attivo e che esista almeno un sink (dispositivo di uscita), anche virtuale.

- **PC sorgente:** va bene qualunque sink, incluso il sink nullo `auto_null` (nessuna cassa
  né scheda audio fisica necessaria). AudioLink cattura `<default sink>.monitor`, cioè tutto
  l'audio che il sistema invia a quel sink. Non serve microfono.
- **PC con le casse:** serve un dispositivo di uscita collegato alle casse (USB, scheda
  interna, HDMI o Bluetooth). Non serve microfono.

Se sul PC sorgente non esiste proprio alcun sink, creane uno virtuale prima di `audiolink setup`:

```bash
pactl load-module module-null-sink sink_name=audiolink_null
pactl set-default-sink audiolink_null
```

Se il sink predefinito del sorgente cambia, la cattura lo segue automaticamente; per fissare
un monitor specifico imposta `monitor=<nome>.monitor` in `~/.config/audiolink/config.toml`
oppure passa `audiolink send --monitor <nome>.monitor`.

## Configurazione per un'altra persona (guidata)

Non serve modificare a mano unit systemd, IP o file del token. Sul PC con le casse:

```bash
audiolink setup
```

Scegli `[1] This PC plays audio`, conferma uscita e indirizzo di rete rilevati, poi copia
sull'altro PC il comando e il codice di abbinamento stampati:

```bash
audiolink setup --join <SPEAKER_IP>:47830
# incolla il codice di 64 caratteri quando richiesto (l'eco è disattivata)
```

`setup` scrive `~/.config/audiolink/config.toml` (0600), salva il token in
`~/.config/audiolink/token` (0600), installa il binario e una unit systemd generica che
legge la configurazione (`--config`), abilita il servizio al boot con
`systemctl --user enable` + `loginctl enable-linger`, lo riavvia e verifica che l'audio
sia collegato. Se qualcosa non va, `audiolink status` mostra ruolo, indirizzi, stato del
servizio, linger e log recenti **senza mai stampare il token**.

Il codice di abbinamento viene letto da stdin senza eco: non finisce mai nella cronologia
della shell, in `ps` né nel journal. I flag CLI espliciti (`--listen`, `--connect`,
`--sink`, `--monitor`, `--chunk-bytes`, `--token-file`) sovrascrivono i valori di
`config.toml`.

## Installazione già effettuata

Token condiviso in `~/.config/audiolink/token` (0600, directory 0700), identico su entrambe
le macchine. Servizi systemd utente abilitati: `audiolink-recv.service` sul PC con le casse,
`audiolink-send.service` sul PC sorgente, con `loginctl enable-linger` per partire anche senza login.

```bash
# stato
systemctl --user status audiolink-recv      # sul PC con le casse
systemctl --user status audiolink-send      # sul PC sorgente
journalctl --user -u audiolink-recv -f
journalctl --user -u audiolink-send -f

# riavvio / stop
systemctl --user restart audiolink-send
systemctl --user stop audiolink-send
```

## Comandi manuali

```bash
audiolink setup                          # configurazione guidata su entrambi i PC
audiolink status                         # stato leggibile
audiolink token generate                 # genera il token (senza --force non sovrascrive)
audiolink recv                           # PC con le casse (default 127.0.0.1:47830)
audiolink send                           # PC sorgente (default 127.0.0.1:47830)
audiolink send --monitor auto_null.monitor --connect 127.0.0.1:47830
audiolink recv --sink alsa_output.usb-... --listen 127.0.0.1:47830
```

Per cambiare token: fermare i due servizi, `audiolink token generate --force` sul PC con le casse,
copiare il file su quello sorgente con permessi 600, riavviare i servizi.

## Installazione dal pacchetto .deb (Debian/Ubuntu)

Scarica il pacchetto già pronto dalla [release v0.1.0](https://github.com/giazack/audiolink/releases/tag/v0.1.0)
(verificandolo con `SHA256SUMS` della stessa release):

```bash
wget https://github.com/giazack/audiolink/releases/download/v0.1.0/audiolink_0.1.0-1_amd64.deb
wget https://github.com/giazack/audiolink/releases/download/v0.1.0/SHA256SUMS
sha256sum -c SHA256SUMS
sudo dpkg -i audiolink_0.1.0-1_amd64.deb
```

Il pacchetto installa `/usr/bin/audiolink`, le unit systemd utente e la documentazione;
`pulseaudio-utils` (`pactl`, `parec`, `paplay`) viene installato come dipendenza. Poi esegui
`audiolink setup` su entrambi i PC per abbinarli e abilitare l'avvio al boot.

## Compilazione (Rust, con cargo)

```bash
cargo test
cargo build --release
sudo install -Dm755 target/release/audiolink /usr/bin/audiolink
```

Oppure creare il pacchetto Debian da una release già compilata:

```bash
packaging/deb/build-deb.sh target/release/audiolink dist
sudo dpkg -i dist/audiolink_0.1.0-1_amd64.deb
```

Poi eseguire `audiolink setup` su entrambi i PC.

## Sicurezza e limiti

- Il token (256 bit) non viaggia mai in chiaro: handshake HMAC-SHA256 challenge-response
  con nonce freschi e label diverse per direzione; confronto a tempo costante;
  una sola sessione attiva, sostituita solo dopo autenticazione.
- `recv` si lega all'IP letterale configurato (loopback finché `audiolink setup` non rileva quello della LAN), non a `0.0.0.0`; al massimo 4 handshake
  concorrenti con deadline assoluta di 3 s; header e lunghezze strettamente validati.
- **L'audio viaggia in chiaro sulla LAN e senza MAC per-frame**: il protocollo autentica
  gli endpoint e controlla la sequenza dei frame, ma non cifra né autentica ogni chunk
  audio. Sulla LAN di casa è accettabile; per una rete non fidata occorre un tunnel
  (WireGuard / SSH / Tailscale) con `recv` in ascolto sul solo indirizzo del tunnel, che
  garantisce anche riservatezza e integrità del flusso.
- Buffer limitati e *drop-oldest*: se `paplay` rallenta o si ferma, `recv` continua a
  leggere il socket e scarta il PCM vecchio (anche dalla pipe di `paplay`, mantenendo
  l'allineamento dei campioni stereo) invece di lasciare accumulare ritardo fisso nei
  buffer TCP; uno scarto viene segnalato nel log al massimo ogni 10 s. Se il blocco
  persiste oltre 2 s, la sessione viene chiusa e `send` si riconnette da zero.
  Dopo una pausa di 0,8 s la latenza torna ai valori base (~25–26 ms).
- Se il PC sorgente va in sospensione o la rete cade, `send` si riconnette automaticamente
  con backoff 1→2→5 s; se `parec` non produce dati per 2 s, viene riavviato.

## Licenza

MIT — vedi [LICENSE](LICENSE). Fornito "as is", senza garanzie né responsabilità.

