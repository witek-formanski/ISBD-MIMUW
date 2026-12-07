# Projekt 3 - wczytywanie danych z pliku CSV

Serwer bazy danych z interfejsem REST z pliku [`interface/dbmsInterface.yaml`](../../interface/dbmsInterface.yaml). Obsługuje tabele (tworzenie, listowanie, usuwanie) oraz zapytania `COPY` i `SELECT`. Zapytanie `SELECT` jest przyjmowane w obu postaciach z interfejsu: `{"tableName": ...}` z wersji 1 (klient `pit/client/openapi1`) i `columnClauses` z `limitClause` z aktualnego pliku `dbmsInterface.yaml` (szczegóły w sekcji [SELECT](#select)). Dane tabel są zapisywane w formacie z projektu 2, a jego bibliotekę (`../proj2`) projekt używa jako warstwy składowania.

## Uruchomienie

Potrzebne są Rust, Cargo i `make`. W katalogu `projects/proj3` należy wykonać:

```sh
make all
./target/release/proj3 --port 8080 --data-dir ./isbd-data
```

| Opcja | Zmienna środowiskowa | Domyślnie | Znaczenie |
| ----- | -------------------- | --------- | --------- |
| `--host` | `ISBD_HOST` | `127.0.0.1` | adres, na którym serwer nasłuchuje |
| `--port` | `ISBD_PORT` | `8080` | port |
| `--data-dir` | `ISBD_DATA_DIR` | `./isbd-data` | katalog z metastore i plikami tabel |
| `--parallel-queries` | `ISBD_PARALLEL_QUERIES` | liczba procesorów, co najmniej 2 | ile zapytań jest wykonywanych jednocześnie |

Opcja ma pierwszeństwo przed zmienną środowiskową. Serwer kończy pracę po `Ctrl+C` lub `SIGTERM`.

### Docker

```sh
make docker            # buduje obraz isbd-mimuw-db:latest
docker run --rm -p 8080:8080 \
    -v /sciezka/do/plikow/csv:/data:ro \
    -v isbd-data:/var/lib/isbd \
    isbd-mimuw-db:latest
```

Kontekstem budowania jest katalog nadrzędny (`projects/`), bo obraz kompiluje też bibliotekę z `proj2`.

Pliki do `COPY` należy zamontować w `/data`. Ścieżka `sourceFilepath` w zapytaniu jest ścieżką widzianą przez serwer, czyli wewnątrz kontenera (np. `/data/people.csv`). Tabele i metastore są w `/var/lib/isbd`. Bez wolumenu przetrwają restart kontenera, ale nie jego usunięcie.

### Testy

```sh
make test   # testy jednostkowe i testy całego API (bez sieci)
make e2e    # testy obrazu Dockera: restart kontenera i usuwanie plików (wymaga Dockera i curl)
make pit    # testy PIT z katalogu pit/ dla projektu 3 (wymaga Go i Dockera)
```

`make e2e` buduje obraz, uruchamia kontener z własnym wolumenem i sprawdza przez REST, że tabele i dane przetrwają zatrzymanie i ponowne uruchomienie kontenera, że serwer kończy pracę poprawnie po `SIGTERM` oraz że `DELETE /table/{tableId}` usuwa pliki danych z wolumenu. Na koniec usuwa kontener i wolumen.

`make pit` buduje obraz, a testy same uruchamiają z niego kontener z katalogiem `pit/tables` zamontowanym w `/data/tables`.

## Architektura

```text
HTTP request ──► api ──► database ──► planner ──► plan ──► executor ──► wynik
                  │                     │                    │
                  │                     ▼                    ▼
                  └─────────────► metastore ◄──── pliki .isbd
```

| Moduł | Odpowiedzialność |
| ----- | ---------------- |
| `api` | Endpointy REST, parsowanie i walidacja żądań, format odpowiedzi i błędów. |
| `database` | Rejestr zapytań od uruchomienia serwera, kolejka wykonania i cykl życia zapytania: `CREATED` → `PLANNING` → `RUNNING` → `COMPLETED`/`FAILED`. |
| `planner` | Zamienia zapytanie na plan: znajduje tabelę w metastore, sprawdza mapowanie kolumn i bierze snapshot tabeli. |
| `executor` | Wykonuje plan: wczytuje CSV i zapisuje nowy plik danych albo czyta pliki tabeli. Nie korzysta z nazw tabel, tylko z planu. |
| `metastore` | Trwały katalog: tabele, ich kolumny i pliki danych. |
| `csv` | Strumieniowy parser CSV. |

`POST /query` sprawdza format żądania i zgodność zapytania z metastore: tabelę, kolumny i mapowanie kolumn. Każdy z tych błędów daje od razu `400` ze wszystkimi problemami, a zapytanie nie trafia do rejestru. Poprawne zapytanie dostaje identyfikator i jest planowane oraz wykonywane w tle. Przy planowaniu te same sprawdzenia są wykonywane ponownie, bo w międzyczasie tabelę można usunąć. Wtedy, podobnie jak przy błędach danych (brak lub zła treść pliku CSV), zapytanie kończy się stanem `FAILED`, a opis błędu jest pod `/error/{queryId}`.

Jednocześnie wykonywanych jest co najwyżej `--parallel-queries` zapytań. Pozostałe czekają w kolejności zgłoszenia i mają w tym czasie stan `CREATED`. Ogranicza to zużycie pamięci przy wielu równoczesnych zapytaniach, np. wielu dużych `SELECT`.

## Metastore

Katalog danych zawiera plik `metastore.json` i podkatalog `files/` z plikami tabel. Każdy plik ma unikatową nazwę `<uuid>.isbd`:

```json
{
  "formatVersion": 1,
  "tables": [
    {
      "id": "347daa24-b73e-4401-96d0-76d0c1f44d03",
      "name": "people",
      "columns": [{ "name": "id", "type": "INT64" }, { "name": "name", "type": "VARCHAR" }],
      "files": [{ "name": "1b6f….isbd", "rows": 5 }]
    }
  ]
}
```

- Każda zmiana katalogu jest zapisywana do pliku tymczasowego, synchronizowana na dysk (`fsync`) i podmieniana przez `rename`, więc po awarii katalog jest w starej albo w nowej wersji.
- Zmiany katalogu są wykonywane po kolei. Nowa wersja staje się widoczna dopiero po zapisie na dysk, a odczyty (lista tabel, planowanie zapytań) korzystają z ostatniej opublikowanej wersji i nie czekają na `fsync` trwającej zmiany.
- W pamięci tabela jest niezmiennym obiektem za `Arc`. Zmiana tworzy nowy obiekt, więc zapytanie, które wzięło snapshot tabeli w fazie planowania, widzi stały zestaw plików do końca wykonania.
- `DELETE /table/{id}` usuwa tabelę z katalogu od razu: kolejne zapytania jej nie widzą, a jej nazwę można użyć ponownie. Pliki zostają na dysku, dopóki używa ich jakieś trwające zapytanie, i są kasowane, gdy zwolni się ostatni snapshot.
- Przy starcie serwer sprawdza, czy katalog zgadza się z plikami: identyfikatory i nazwy tabel są unikatowe, każdy plik danych występuje raz, istnieje, da się go odczytać i ma schemat swojej tabeli. Jeśli nie, serwer nie startuje i wypisuje listę problemów, bo brak pliku oznacza utratę danych tabeli. Dopiero potem usuwa z `files/` pliki, których nie ma w katalogu, np. pozostałości przerwanego `COPY`.

## COPY

- Plik CSV jest czytany strumieniowo, po co najwyżej 1024 wiersze (`BATCH_SIZE`). Każdy `COPY` zapisuje jeden nowy plik danych. Do tabeli w metastore ten plik trafia dopiero po wczytaniu całego CSV i zapisaniu pliku na dysk. Inne zapytania widzą więc wszystkie wiersze z danego `COPY` albo żaden. Błąd w dowolnym wierszu przerywa operację i usuwa plik, a tabela się nie zmienia. Równoległe `COPY` do jednej tabeli dopisują osobne pliki.
- Format CSV: pola oddzielone przecinkami, wiersze zakończone `\n` lub `\r\n`. Pole w cudzysłowach może zawierać przecinki, znaki nowej linii i cudzysłowy zapisane jako `""`. Puste linie są pomijane, więc pusty napis w tabeli z jedną kolumną trzeba zapisać jako `""`. BOM UTF-8 na początku pliku jest ignorowany.
- `doesCsvContainHeader: true` pomija pierwszy wiersz.
- INT64 jest parsowany po obcięciu białych znaków, a VARCHAR wczytywany bez zmian. Wartość NULL nie jest wspierana przez bazę, więc puste pole INT64 jest błędem.
- Bez `destinationColumns` kolumny CSV są przypisywane do kolumn tabeli według kolejności i liczba pól w każdym wierszu musi się zgadzać z liczbą kolumn tabeli.
- `destinationColumns[i]` to nazwa kolumny tabeli dla `i`-tej kolumny CSV. Każda kolumna tabeli musi wystąpić na liście dokładnie raz. Pusty napis na liście pomija daną kolumnę CSV, a kolumny CSV za końcem listy są pomijane.

## SELECT

Obie postacie zapytania czytają jedną tabelę:

```json
{"tableName": "people"}
```

```json
{
  "columnClauses": [
    {"tableName": "people", "columnName": "name"},
    {"tableName": "people", "columnName": "age"}
  ],
  "limitClause": {"limit": 10}
}
```

- `{"tableName": ...}` (wersja 1 interfejsu) zwraca wszystkie kolumny tabeli.
- `columnClauses` zwraca podane kolumny w podanej kolejności. Kolumna może wystąpić kilka razy. Odwołanie bez `columnName` oznacza wszystkie kolumny tabeli. Wszystkie odwołania muszą dotyczyć tej samej tabeli.
- `limitClause` ogranicza liczbę wierszy wyniku. Odczyt plików kończy się po zebraniu tylu wierszy.
- Wyrażenia spoza projektu 3, czyli literały, funkcje, operatory, `whereClause` i `orderByClause`, dają `400`. Klauzule o wartości `null` (oraz pusta lista `orderByClause`) są traktowane jak pominięte.
- `GET /query/{queryId}` zwraca definicję w postaci, w jakiej przyszła.

Wykonanie:

- `SELECT` czyta pliki ze snapshotu tabeli i trzyma wynik w pamięci jako batche z projektu 2, aż klient wywoła `/result/{queryId}` z `flushResult: true`. Później wynik nie jest już dostępny (`400`), a `isResultAvailable` ma wartość `false`. Batche zawierają tylko kolumny potrzebne do wyniku, a kolumna wybrana kilka razy jest w nich zapisana raz.
- Wynik to jeden element tablicy `QueryResult`, który zawiera wszystkie wiersze. `rowLimit` ogranicza liczbę zwracanych wierszy.
- Kolejność wierszy wynika z kolejności `COPY`, ale interfejs jej nie gwarantuje.

## Ograniczenia

- Wynik `SELECT` musi zmieścić się w pamięci.
- Lista zapytań (`/queries`) obejmuje tylko zapytania od ostatniego uruchomienia serwera. Trwałe są tylko tabele i ich dane.
