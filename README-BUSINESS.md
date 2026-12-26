> Hinweis: Dieses Dokument beschreibt den fachlichen Bestell-Ablauf. Er ist seit dem
> Umbau kein fest programmiertes Verhalten mehr, sondern ein Beispiel in `machines/`.
> Endpunkte, Tabellen und Details können abweichen; massgebend ist `README.md`.

# FineStateMachine fuer Fachbereich und Management

Diese Beschreibung erklaert FineStateMachine ohne Implementierungsdetails. Sie richtet sich an Fachbereich, Betrieb, Management und Projektleitung.

## Kurzfassung

FineStateMachine ist eine generische Plattform, um Auftraege strukturiert durch ihren Lebenszyklus zu fuehren.

Sie beantwortet drei zentrale Fragen:

1. In welchem Zustand befindet sich ein Auftrag gerade?
2. Warum befindet er sich in genau diesem Zustand?
3. Wie kann bei Problemen sauber weitergearbeitet werden?

Das System ist nicht auf einen einzelnen Use Case begrenzt. Es kann fuer Warenbestellungen, Telekommunikationsprozesse, IT-Services oder andere Fulfillment-Szenarien verwendet werden.

## Welches Problem wird geloest

In vielen Prozessen gibt es heute dieselben Herausforderungen:

- Ein fachlicher Auftrag besteht aus mehreren Teilauftraegen.
- Verschiedene Fremdsysteme sind an der Bearbeitung beteiligt.
- Der Gesamtstatus ist oft schwer nachvollziehbar.
- Bei Fehlern ist unklar, ob man neu starten, warten oder gezielt weitermachen soll.
- Support sieht haeufig nur einen Fehler, aber nicht die eigentliche Ursache.

FineStateMachine fuehrt diese Welt in einem klaren Modell zusammen:

- ein uebergeordneter Auftrag
- mehrere untergeordnete Orders
- transparente Statuslogik
- nachvollziehbare Entscheidungen
- geordnete Wiederaufnahme bei Fehlern

## Das Grundmodell

### 1. OrderComposition

Die `OrderComposition` ist der fachliche Gesamtauftrag.

Beispiel:

- Ein Kundenauftrag fuer einen Breitbandanschluss
- Ein IT-Service-Auftrag mit mehreren Provisionierungsschritten
- Eine Bestellung mit mehreren Produktbestandteilen

### 2. Child Orders

Eine Composition enthaelt mehrere einzelne Orders.

Beispiel:

- Anschluss bestellen
- Router bereitstellen
- Service aktivieren
- Kundenbenachrichtigung ausloesen

Jede einzelne Order hat:

- eigene UUID
- eigenen Status
- eigene Historie
- eigene Fehler- und Wiederanlauf-Informationen

### 3. Order Items und Characteristics

Jede Order enthaelt fachliche Objekte mit Merkmalen.

Beispiele fuer Characteristics:

- Warenwelt
  `product_id`, `product_name`, `quantity`, `shipping_address`
- Telco
  `access_type`, `broadband_profile`, `service_address`
- IT-Service
  `tenant`, `device`, `service_code`, `policy`

Wichtig:

- Das Modell ist offen und erweiterbar.
- Es muss nicht pro Use Case neu entwickelt werden.
- Neue fachliche Attribute koennen als weitere Characteristics aufgenommen werden.

## Das Statusmodell

FineStateMachine trennt bewusst zwischen Detailstatus und Managementstatus.

### Detailstatus auf Child-Ebene

Einzelne Orders koennen fachlich feiner sein:

- `Entered`
- `Submitted`
- `Decomposed`
- `InProgress`
- `Held`
- `Failed`
- `Cancelled`
- `Completed`

### Abstraktion fuer die Uebersicht

Diese Detailstatus werden intern in groebere Kategorien ueberfuehrt:

- `PreExecution`
- `Executing`
- `Waiting`
- `Failed`
- `Cancelled`
- `Completed`

### Uebergeordneter Parent-Status

Fuer die Managementsicht wird daraus ein klarer Parent-Status gebildet:

- `Entered`
- `InProgress`
- `Held`
- `Failed`
- `Cancelled`
- `Completed`

Damit bleibt die Uebersicht einfach, waehrend im Hintergrund trotzdem fachliche Tiefe erhalten bleibt.

## Warum dieser Aufbau wichtig ist

Management und Fachbereich brauchen in der Regel keine Task- oder Integrationsdetails. Sie wollen wissen:

- ist der Auftrag angekommen
- wird gerade gearbeitet
- wartet der Auftrag
- ist etwas gescheitert
- wurde der Auftrag storniert
- ist der Auftrag abgeschlossen

Support und Entwicklung brauchen dagegen sehr wohl die Details. FineStateMachine bietet beides:

- einfache Parent-Sicht fuer die Uebersicht
- tiefe Child-Sicht fuer Analyse und Betrieb

## Beispiel fuer die Statusableitung

Ein Gesamtauftrag besteht aus drei Child Orders:

- Order A = `Completed`
- Order B = `Cancelled`
- Order C = `Cancelled`

Dann ist der Parent-Status:

- `Cancelled`

Ein anderes Beispiel:

- Order A = `Completed`
- Order B = `InProgress`
- Order C = `Entered`

Dann ist der Parent-Status je nach Rollup-Regel:

- `Entered` oder `InProgress`

Wichtig ist: Die Regel ist definiert und nicht zufaellig.

## Nord und Sued

Das System unterscheidet, woher Informationen kommen.

### Northbound

Northbound bedeutet:

- Benutzer
- Portale
- interne Fachanwendungen
- API-Aufrufe

### Southbound

Southbound bedeutet:

- Fremdsysteme
- Provisioning-Systeme
- Netzsysteme
- Lieferanten- oder Partner-Services

Diese Trennung ist fachlich wichtig, weil ein Benutzerwunsch nicht automatisch dasselbe ist wie eine bestaetigte Ausfuehrung.

## Beispiel: Benutzer will abbrechen

Ein Benutzer fordert an, dass eine Order storniert werden soll.

Der Ablauf ist dann:

1. Der Wunsch kommt aus Norden.
2. Die Order wird auf Warten gesetzt.
3. Das Fremdsystem wird angefragt.
4. Erst wenn das Fremdsystem bestaetigt, wird die Order wirklich `Cancelled`.

Wenn das Fremdsystem ablehnt, wird die Order nicht faelschlich als storniert markiert.

Das verhindert fachlich falsche Zustaende.

## Fehlerbehandlung

FineStateMachine unterscheidet Fehlerarten:

- `Business`
  fachlicher Fehler, zum Beispiel Produkt nicht zulaessig
- `System`
  technischer Fehler, zum Beispiel Timeout oder Systemfehler

Dadurch kann besser entschieden werden:

- warten
- erneut versuchen
- komplett neu starten
- manuell eingreifen

## Wiederaufnahme statt kompletter Neustart

Ein grosser Vorteil ist die gezielte Wiederaufnahme.

### Retry ab Fehlerpunkt

Wenn ein Lauf scheitert, kann gezielt ab dem Fehlerpunkt weitergemacht werden.

Nutzen:

- bereits erfolgreich erledigte Schritte bleiben erhalten
- weniger Last auf Fremdsystemen
- schnellere Wiederherstellung
- weniger manuelle Arbeit

### Initial wiederholen

Wenn noetig, kann auch bewusst alles von vorne erneut ausgelost werden.

Nutzen:

- sauberer Neustart
- sinnvoll bei inkonsistentem Zwischenstand
- bewusst getrennt vom normalen Retry

## Service und Inventory

Nach erfolgreichem Abschluss entsteht aus dem Auftrag ein `Service`.

Dieser Service wird dann als aktiver Bestand im `Inventory` gespeichert.

Das bedeutet:

- die Bestell- und Fulfillment-Welt endet nicht einfach
- das Ergebnis wird als aktiver Betriebszustand weitergefuehrt

So entsteht eine saubere Linie von:

- Auftrag
- Bearbeitung
- Aktivierung
- aktivem Bestand

## DEMATO

DEMATO ist die Management- und Support-Oberflaeche.

Sie zeigt nicht nur den aktuellen Status, sondern auch den Grund fuer diesen Status.

### Was man in DEMATO sieht

- alle Compositions
- alle Child Orders
- Parent-Status
- Child-Status
- Characteristics
- Fehler und Ablehnungen
- Retry- und Restart-Informationen
- Event-Historie
- Outbox- und Retry-Sicht
- Drilldown nach UUIDs

### Nutzen fuer verschiedene Rollen

- Management
  klare Uebersicht ueber Mengen, Status und Problemfaelle
- Fachbereich
  Transparenz ueber fachliche Bearbeitung
- Betrieb
  schneller Drilldown auf Stoerungen
- Entwicklung
  nachvollziehbare technische und fachliche Ursachen
- 3rd-Level-Support
  Antwort auf die Frage: "Warum ist dieser Auftrag genau in diesem Zustand?"

## Warum DEMATO wichtig ist

In vielen Systemen sieht man nur:

- `failed`
- `pending`
- `done`

Das reicht fuer echten Betrieb nicht.

DEMATO zeigt zusaetzlich:

- welches Event den Zustand gesetzt hat
- welche Quelle ihn ausgeloest hat
- welche Order fuer den Parent entscheidend war
- welche Correlation-ID beteiligt war
- ob es sich um Business- oder System-Failure handelt

## Nutzen fuer das Unternehmen

### Fachlicher Nutzen

- einheitliche Bearbeitung unterschiedlicher Auftragsarten
- klare Statuslogik
- besser nachvollziehbare Fachprozesse
- sauberer Uebergang in den aktiven Servicebestand

### Operativer Nutzen

- weniger Blindflug im Support
- gezielte Wiederaufnahme statt Vollneustart
- nachvollziehbare Eskalationen
- geringere Bearbeitungszeit bei Fehlern

### Technischer Nutzen

- generisches Modell statt Einzelloesung pro Use Case
- offene Attribute statt festem Schema pro Fachprozess
- saubere Integration von Northbound und Southbound
- persistente Historie und Idempotenz

## Wofuer das System gedacht ist

FineStateMachine eignet sich besonders fuer Prozesse mit:

- mehreren Teilauftraegen
- mehreren beteiligten Systemen
- hohem Bedarf an Nachvollziehbarkeit
- wiederkehrenden Fehlerbildern
- Bedarf an Retry, Restart und gezielter Wiederaufnahme

## Wofuer das System nicht primaer gedacht ist

FineStateMachine ist nicht:

- das ERP selbst
- das CRM selbst
- ein Queue-Broker
- ein Ersatz fuer spezialisierte Fremdsysteme

Es ist die steuernde und nachvollziehbare Schicht dazwischen.

## Entscheidender Mehrwert

Der wichtigste Mehrwert ist nicht nur "eine State Machine", sondern:

- eine fachlich verstaendliche State Machine
- mit sauberer Aggregation
- mit echter Wiederaufnahme
- mit persistierter Historie
- mit transparenter Erklaerung im UI

## Empfohlene Lesereihenfolge

- Diese Datei fuer Fachbereich und Management
- [README.md](README.md) fuer technische und architektonische Details
- [demato.auth.example.json](demato.auth.example.json) fuer Betriebs- und Auth-Konfiguration
