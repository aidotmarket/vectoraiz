"""One private framed scan per isolated, sandbox-inheriting Python process."""
import hashlib
import json
import logging
from pathlib import Path
import struct
import sys
import unicodedata

MAX_FRAME = 32 * 1024 * 1024
ROOT = Path(__file__).resolve().parent
FAMILIES = {"en": "en_core_web", "de": "de_core_news", "fr": "fr_core_news", "nl": "nl_core_news"}
LOCALES = {"en-US": "en", "en-GB": "en", "de-DE": "de", "fr-FR": "fr", "nl-NL": "nl"}


def valid_nir(value):
    base = value.replace(" ", "").replace("-", "").upper()
    if base[5:7] in ("2A", "2B"):
        base = base[:5] + {"2A": "19", "2B": "18"}[base[5:7]] + base[7:]
    return int(base[-2:]) == 97 - int(base[:-2]) % 97


def valid_bsn(value):
    digits = [int(c) for c in value.zfill(9)]
    return any(digits) and (sum(i * d for i, d in zip(range(9, 1, -1), digits)) - digits[-1]) % 11 == 0


def header_key(text):
    return " ".join("".join(c if c.isalnum() else " " for c in
                            unicodedata.normalize("NFC", text).casefold()).split())


def read_request():
    stream = sys.stdin.buffer
    length, = struct.unpack("<I", stream.read(4))
    if length > MAX_FRAME:
        raise ValueError("oversized scan request")
    data = stream.read(length)
    if len(data) != length or stream.read(1):
        raise ValueError("incomplete or trailing scan input")
    request = json.loads(data)
    if set(request) != {"locale", "units"} or request["locale"] not in LOCALES:
        raise ValueError("invalid scan request")
    units = request["units"]
    if (not isinstance(units, list) or len(units) > 100_000
            or any(not isinstance(unit, str) or len(unit.encode()) > 256 * 1024 for unit in units)):
        raise ValueError("invalid scan units")
    return request


class RefuseIncomplete(logging.Handler):
    def emit(self, record):
        raise RuntimeError("recognizer reported incomplete analysis")


def build_analyzer():
    import regex
    import spacy
    import tldextract
    import yaml
    from presidio_analyzer import AnalyzerEngine, Pattern, PatternRecognizer, RecognizerRegistry
    from presidio_analyzer.nlp_engine import NerModelConfiguration, SpacyNlpEngine
    from presidio_analyzer.predefined_recognizers import (
        DeIdCardRecognizer, DePlzRecognizer, DeTaxIdRecognizer, EmailRecognizer, IbanRecognizer,
        NhsRecognizer, PhoneRecognizer, UkNinoRecognizer, UkPostcodeRecognizer, UsSsnRecognizer,
    )

    # EmailRecognizer calls tldextract.extract(), not an injected instance.
    tldextract.extract = tldextract.TLDExtract(
        suffix_list_urls=(), cache_dir=None, fallback_to_snapshot=True)
    logger = logging.getLogger("presidio-analyzer")
    logger.setLevel(logging.WARNING)
    logger.handlers[:] = [RefuseIncomplete(logging.WARNING)]
    logger.propagate = False

    conf = yaml.safe_load((ROOT / "recognizers.yml").read_text(encoding="utf-8"))
    models = json.loads((ROOT / "models.json").read_text(encoding="utf-8"))
    if set(models) != set(FAMILIES) or set(models.values()) - {"sm", "md"} or conf["version"] != 1:
        raise ValueError("invalid local model set")
    mapping = {label: "PERSON" for label in conf["person_labels"].values()}
    nlp = SpacyNlpEngine(ner_model_configuration=NerModelConfiguration(
        model_to_presidio_entity_mapping=mapping))
    # Set only locally resolved pipelines. The stock engine's load() can download.
    nlp.nlp = {}
    ignored_labels = set()
    for lang, family in FAMILIES.items():
        name = f"{family}_{models[lang]}"
        path = ROOT / "python/lib/python3.12/site-packages" / name / f"{name}-3.8.0"
        if not path.is_dir():
            raise FileNotFoundError("missing pinned model")
        model = spacy.load(path)
        model_labels = set(model.get_pipe("ner").labels)
        if conf["person_labels"][lang] not in model_labels:
            raise ValueError("person label missing from pinned model")
        ignored_labels.update(model_labels - mapping.keys())
        nlp.nlp[lang] = model
    nlp.ner_model_configuration.labels_to_ignore = ignored_labels

    registry = RecognizerRegistry(supported_languages=list(FAMILIES))
    registry.add_nlp_recognizer(nlp)
    entities = {"PERSON": "person"}
    for lang in FAMILIES:
        for cls, external, local, kwargs in (
            (EmailRecognizer, "EMAIL_ADDRESS", "email", {}),
            (PhoneRecognizer, "PHONE_NUMBER", "phone", {"supported_regions": conf["phones"]}),
            (IbanRecognizer, "IBAN_CODE", "iban", {}),
        ):
            registry.add_recognizer(cls(supported_language=lang, **kwargs))
            entities[external] = local
    for cls, lang, external, local in (
        (UsSsnRecognizer, "en", "US_SSN", "national_id"),
        (NhsRecognizer, "en", "UK_NHS", "national_id"),
        (UkNinoRecognizer, "en", "UK_NINO", "national_id"),
        (UkPostcodeRecognizer, "en", "UK_POSTCODE", "address"),
        (DeIdCardRecognizer, "de", "DE_ID_CARD", "national_id"),
        (DeTaxIdRecognizer, "de", "DE_TAX_ID", "national_id"),
        (DePlzRecognizer, "de", "DE_PLZ", "address"),
    ):
        registry.add_recognizer(cls(supported_language=lang))
        entities[external] = local

    class CheckedId(PatternRecognizer):
        def __init__(self, locale, entity, pattern, checksum):
            super().__init__(entity, patterns=[Pattern(entity, pattern, 0.6)], supported_language=locale)
            self.checksum = checksum

        def validate_result(self, pattern_text):
            return self.checksum(pattern_text)

    labels = {}
    for lang, entity, checksum in (("fr", "FR_NIR", valid_nir), ("nl", "NL_BSN", valid_bsn)):
        rule = conf["national_ids"][lang]
        registry.add_recognizer(CheckedId(lang, entity, rule["pattern"], checksum))
        entities[entity] = "national_id"
        labels[entity] = (regex.compile(
            rf"(?<![\p{{L}}\p{{N}}])(?:{rule['label']})\h*[:=]\h*([^\r\n;]+)",
            flags=regex.IGNORECASE,
        ), regex.compile(rule["pattern"], regex.IGNORECASE), checksum)

    for lang, regions in (("en", ("US", "GB")), ("de", ("DE",)), ("fr", ("FR",)), ("nl", ("NL",))):
        patterns = [Pattern(f"{region}_address_{index}", rule, 0.6)
                    for region in regions for index, rule in enumerate(conf["addresses"][region])]
        registry.add_recognizer(PatternRecognizer("ESTATE_ADDRESS", patterns=patterns, supported_language=lang))
    entities["ESTATE_ADDRESS"] = "address"
    headers = {header_key(label) for labels_in_lang in conf["headers"].values() for label in labels_in_lang}
    analyzer = AnalyzerEngine(registry=registry, nlp_engine=nlp, supported_languages=list(FAMILIES))
    return analyzer, entities, labels, headers


def scan_units(request, analyzer, entities, labels, headers):
    configured = LOCALES[request["locale"]]
    # There is no trustworthy language tag on C1 units. Treat them as ambiguous,
    # including isolated table values, and union all four language registries.
    languages = [configured, *(lang for lang in FAMILIES if lang != configured)]
    values = request["units"]
    findings = [set() for _ in values]
    for lang in languages:
        processed = analyzer.nlp_engine.process_batch(values, lang, batch_size=32)
        for index, (original, (text, artifacts)) in enumerate(zip(values, processed, strict=True)):
            if text != original:
                raise ValueError("NLP pipeline changed the scan input")
            for hit in analyzer.analyze(text=text, language=lang, nlp_artifacts=artifacts):
                findings[index].add((entities[hit.entity_type], hit.start, hit.end))
    for text, hits in zip(values, findings, strict=True):
        for label, syntax, checksum in labels.values():
            for match in label.finditer(text, timeout=1):
                start, end = match.span(1)
                while end > start and text[end - 1].isspace():
                    end -= 1
                value = text[start:end]
                if value and not (syntax.fullmatch(value) and checksum(value)):
                    hits.add(("labelled_candidate", start, end))
    result = []
    for value, hits in zip(values, findings, strict=True):
        # Remove nested duplicate detections of one entity, keeping boundaries
        # of distinct detections (and distinct entity types) intact.
        ordered = sorted(hits, key=lambda hit: (hit[0], hit[1], -hit[2]))
        rows = []
        last_kind, furthest = None, 0
        for kind, start, end in ordered:
            if kind != last_kind or end > furthest:
                rows.append({"entity": kind, "start": start, "end": end})
                last_kind, furthest = kind, end
        result.append({"unit_sha256": hashlib.sha256(value.encode()).hexdigest(),
                       "label": header_key(value) in headers, "findings": rows})
    return result


def self_test():
    import requests
    from unittest.mock import patch

    attempts = []

    def trap(*_args, **_kwargs):
        attempts.append(True)
        raise AssertionError("network attempt in estate scanner")

    def audit(event, _args):
        if event in {"socket.connect", "socket.getaddrinfo", "socket.gethostbyname"}:
            trap()

    sys.addaudithook(audit)
    requests.sessions.Session.send = trap
    from presidio_analyzer import pattern_recognizer

    for locality, numeric in (("2A", "19"), ("2B", "18")):
        key = 97 - int(f"18402{numeric}123456") % 97
        assert valid_nir(f"1 84 02 {locality} 123 456 {key:02d}")
        assert not valid_nir(f"1 84 02 {locality} 123 456 {key - 1:02d}")
    assert valid_bsn("123456782") and not valid_bsn("123456783") and not valid_bsn("00000000")
    engine = build_analyzer()
    values = ["fixture@example.com", "fixture@fake.invalid", "+1 202-555-0142", "+44 121 234 5678",
              "+49 30 123456", "+33 1 23 45 67 89", "+31 6 12345678", "BSN: 123456783",
              "BSN: 123456782", "00000000", "BSN: unsupported", "26 Willow Lane, LS2 9JT",
              "Musterstraße 18, 12345 Berlin", "10 rue des Érables, 69003 Lyon",
              "Kalverstraat 11, 1012 NX Amsterdam", "14 Cedar Road, 02139"]
    result = scan_units({"locale": "nl-NL", "units": values}, *engine)
    expected = ["email", None, "phone", "phone", "phone", "phone", "phone", "labelled_candidate",
                "national_id", None, "labelled_candidate", "address", "address", "address",
                "address", "address"]
    for row, entity in zip(result, expected, strict=True):
        categories = {hit["entity"] for hit in row["findings"]}
        if entity is not None:
            assert entity in categories, (entity, categories)
        else:
            assert "email" not in categories and "national_id" not in categories, categories
    people = {
        "en": ("Alice Morgan", "Alice Morgan signed the document yesterday.", "The box is empty."),
        "de": ("Anna Schneider", "Anna Schneider hat den Vertrag unterschrieben.", "Die Kiste ist leer."),
        "fr": ("Marie Dupont", "Marie Dupont a signé le contrat hier.", "La boîte est vide."),
        "nl": ("Jan de Vries", "Jan de Vries heeft het contract ondertekend.", "De doos is leeg."),
    }
    analyzer = engine[0]
    for language, (name, sentence, negative) in people.items():
        hits = analyzer.analyze(text=sentence, language=language, entities=["PERSON"])
        assert any(sentence[hit.start:hit.end] == name for hit in hits), language
        assert not analyzer.analyze(text=negative, language=language, entities=["PERSON"]), language
    clean, = scan_units({"locale": "en-GB", "units": ["the box is empty."]}, *engine)
    assert not clean["findings"] and not clean["label"]
    for header in ("Customer Name", "Tel", "E-mail address"):
        assert header_key(header) in engine[3]
    assert header_key("contact centre status") not in engine[3]

    # Force the pinned PatternRecognizer's real timeout path on a benign unit.
    with patch.object(pattern_recognizer, "REGEX_TIMEOUT_SECONDS", 0):
        assert exit_status(lambda: scan_units({"locale": "en-GB", "units": ["fixture@example.com"]},
                                              *engine)) == 75
    assert not attempts, "network attempt during cold validation"
    print("Offline scanner checks passed for four person models, clean controls, five phone regions, "
          "checksums, addresses, email and recognizer timeout refusal.")


def main():
    request = read_request()
    result = scan_units(request, *build_analyzer())
    payload = json.dumps(result, ensure_ascii=False, separators=(",", ":")).encode()
    if len(payload) > MAX_FRAME:
        raise ValueError("scan result exceeds frame bound")
    sys.stdout.buffer.write(struct.pack("<I", len(payload)))
    sys.stdout.buffer.write(payload)


def exit_status(run):
    try:
        run()
        return 0
    except MemoryError:
        return 73
    except (ImportError, FileNotFoundError):
        return 74
    except Exception:
        # There is deliberately no exception output with input or model text.
        return 75


if __name__ == "__main__":
    if sys.argv[1:] == ["--self-test"]:
        self_test()
    else:
        sys.exit(exit_status(main))
