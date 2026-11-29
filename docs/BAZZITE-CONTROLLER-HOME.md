# Bazzite Controller-Home – manuelle Prüfung

Stand: 29. November 2026  
Status: **Anleitung vorbereitet; die Bazzite-Ausführung steht aus.** Die
Entwicklungsumgebung ist Manjaro/KDE/Wayland.

Diese Anleitung prüft den globalen Controller-Home-Chord auf Bazzite KDE/
Wayland. Sie ändert keine Controller-Grabs, installiert keinen Daemon und
startet CapyDeck nicht mit Root-Rechten.

## 1. Voraussetzungen

- Bazzite KDE Plasma, Wayland-Session
- CapyDeck 0.6.2 oder neuer
- ein Controller, per USB oder Bluetooth verbunden
- ein laufendes CapyDeck-Fenster für die Aktivierungsprüfung (optional)

## 2. Ausgangszustand erfassen

```bash
capydeck --diagnose-controller=30
```

Die Ausgabe zeigt unter anderem:

- `System: atomic=… bazzite=… ujust=…`
- `Gruppe input definiert: …`
- `Gruppen: effektiv=… konfiguriert=… status=…`
- `Gamepad-Zugriff: Ok | NoGamepad | PermissionDenied | Unknown`
- erkannte `/dev/input/event*`-Gamepads mit Name, virtuellem Status,
  Lesbarkeit und Öffnungsfehler
- die aktive Home-Kombination
- `/dev/input`-Tastenereignisse **nur vom Controller**, keine Tastatur
- bei erkanntem Chord: `[home] HomeAction::ActivateCapyDeck ausgelöst`
- danach das Ergebnis von `--activate` (`Accepted`, `NotRunning`, …)

Alternativ läuft die Diagnose ohne `=30` bis `Ctrl+C`.

## 3. Berechtigung prüfen

### Fall A: `Gamepad-Zugriff: Ok`

Die aktive Sitzung hat bereits Zugriff, typischerweise über eine
udev-/uaccess-ACL. **Keine Gruppenänderung nötig.** Weiter mit Schritt 5.

Hinweis: Die Gruppe `input` ist breiter als Gamepads und umfasst auch andere
Eingabegeräte. CapyDeck selbst öffnet nur erkannte Gamepad-Eventgeräte. Wenn
eine uaccess-ACL bereits funktioniert, wird sie nicht durch eine
Gruppenmitgliedschaft ersetzt.

### Fall B: `Gamepad-Zugriff: PermissionDenied`

Zuerst prüfen, ob die Gruppe nur noch nicht wirksam ist:

```bash
id -nG
getent group input || grep '^input:' /usr/lib/group /lib/group
```

Auf Bazzite den offiziellen Weg verwenden:

```bash
ujust add-user-to-input-group add
```

oder:

**Bazzite Portal → Tweak System → Add input to user groups**

Danach **einmal ab- und wieder anmelden**. Kein Root-Start von CapyDeck.

CapyDeck kann den Bazzite-Weg auch über den eigenen Dialog anbieten:

```bash
capydeck --setup-input-permissions
```

Auf Bazzite wird dabei `ujust add-user-to-input-group add` verwendet, nicht
ein blindes Bearbeiten von `/etc/group`. Erfolg wird anschließend über die
tatsächliche Gruppenmitgliedschaft und den Gerätezugriff verifiziert.

### Fall C: Gruppe aktiv, Gerätezugriff weiterhin verweigert

```text
Gamepad-Zugriff: PermissionDenied
Gruppenstatus: Active
```

Dann ist eine weitere Gruppenänderung **nicht** die Lösung. Prüfen:

- udev-/uaccess-ACL der aktiven Sitzung,
- Seat-/Session-Zuordnung (logind),
- ob ein anderer Prozess das Gerät exklusiv hält.

Details liefert `capydeck --diagnose-controller`.

### Fall D: Keine Gamepads gefunden

```text
Gamepad-Zugriff: NoGamepad
```

- Controller anschließen/einschalten.
- `ls -l /dev/input/event* /dev/input/js*` prüfen.
- `evtest` oder `jstest` nur zur Hardwareprüfung verwenden.

## 4. Home-Chord prüfen

Mit laufendem CapyDeck:

1. `capydeck --diagnose-controller` starten.
2. **Start + Select** (oder die in Admin → Einstellungen gewählte Alternative)
   mindestens **2 Sekunden** halten.
3. Erwartete Diagnoseausgabe:
   ```text
   [button] … Start gedrückt
   [button] … Select gedrückt
   [chord] Start der Haltezeit für StartSelect
   [home] HomeAction::ActivateCapyDeck ausgelöst
   [activation] Accepted: …
   ```
4. CapyDeck sollte in den Vordergrund kommen.

Wenn die Tasten erscheinen, aber keine HomeAction:

- Haltezeit wirklich ≥ 2 s?
- richtige Kombination in den Einstellungen?
- Diagnoseausgabe auf `[chord]` prüfen.

Wenn die HomeAction erscheint, aber die Aktivierung nicht:

- `capydeck --activate` separat testen,
- KDE/KWin-Fokusregeln und Wayland-Aktivierungs-Token prüfen,
- `--diagnose-window` im CapyDeck-Log auswerten.

## 5. Konflikte mit Steam Input / InputPlumber

Die Diagnose zeigt, ob `inputplumber` als Dienst aktiv ist, und meldet
Geräteöffnungsfehler wie `EBUSY` oder `EACCES`.

Typische Fälle:

| Beobachtung | Wahrscheinliche Ursache |
|---|---|
| Gerät im Sysfs vorhanden, aber nicht lesbar (`EACCES`) | fehlende Gruppen-/ACL-Berechtigung |
| Gerät lesbar, aber keine gilrs-Events | exklusiver Zugriff, z. B. Steam Input/InputPlumber |
| Gerät nicht lesbar (`EBUSY`) | exklusiver Gerätezugriff eines anderen Prozesses |
| Controller in Steam sichtbar, in CapyDeck nicht | Steam Input/InputPlumber-Konflikt oder fehlende Rechte |
| Events kommen, aber HomeAction nicht | Chord-Konfiguration/Haltezeit |

CapyDeck greift **nicht exklusiv** zu, erzeugt keine virtuellen Controller und
injiziert keine Eingaben. Ein Konflikt wird nicht durch Beenden fremder
Prozesse „gelöst“; Steam Input/InputPlumber müssen vom Benutzer bewusst
deaktiviert oder umkonfiguriert werden.

## 6. Ergebnisprotokoll

```text
Datum:
Bazzite-Version/Kernel:
Desktop/Session:
CapyDeck-Version:
Controller/Verbindung:
capydeck --diagnose-controller: Gamepad-Zugriff=
Gruppenstatus effektiv/konfiguriert:
Ujust/Bazzite Portal verwendet:
Home-Chord:
Events empfangen: ja/nein
HomeAction ausgelöst: ja/nein
Aktivierung: Accepted/NotRunning/Unavailable
Steam Input/InputPlumber aktiv:
Abweichungen:
Status: bestanden / teilweise / fehlgeschlagen
```

## 7. Offene Punkte

- Die Bazzite-Ausführung wurde durch den Entwicklungsagenten **nicht**
  durchgeführt; die Anleitung ist für den Betreiber vorbereitet.
- Steuert ein realer Controller unter Bazzite zuverlässig? Offen.
- Verhalten mit aktivem Steam Input/InputPlumber auf Bazzite? Offen.
- GNOME/XFCE und SteamOS Gaming Mode sind nicht Teil dieser Anleitung.
