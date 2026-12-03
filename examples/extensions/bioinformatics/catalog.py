"""Static provider catalog shared by the registry, docs and tests.

Provider names are declared here once. The registry imports ``PROVIDERS`` from
this module and never discovers providers by scanning the filesystem, so an
enabled provider must be listed here and implemented under ``providers/``.
Categories and the environment-variable map mirror the original project.
"""
from __future__ import annotations

CATEGORIES: dict[int, tuple[str, tuple[str, ...]]] = {
    1: ("Sequence and genome annotation", (
        "ncbi", "ena", "ensembl", "sra", "cncb", "ucsc", "vep", "mygene",
        "hgnc", "taxonomy", "variation", "encode", "datasets", "rnacentral", "bvbrc", "gnomad")),
    2: ("Protein and structure", (
        "uniprot", "pdb", "pdbe", "alphafold", "emdb", "interpro")),
    3: ("Pathways, networks and enrichment", (
        "kegg", "reactome", "string", "intact", "biogrid", "gprofiler",
        "msigdb", "quickgo", "bigg", "complexportal", "enrichr", "jaspar",
        "omnipath", "wikipathways", "stitch")),
    4: ("Expression and single cell", (
        "gtex", "hpa", "bgee", "panglao", "singlecell", "expressionatlas")),
    5: ("Disease, clinical and drug", (
        "gdc", "cbioportal", "depmap", "civic", "clinvar", "disgenet",
        "mondo", "hpo", "pharmgkb", "opentargets", "gwas", "chembl", "panelapp",
        "pubchem", "clinicaltrials", "unichem", "rxnorm", "dgidb")),
    6: ("Archives, literature and terminology", (
        "biostudies", "publications", "mesh", "ols", "pride", "metabolights")),
    7: ("Model organisms and comparative genomics", (
        "alliance", "phytozome", "opentree")),
    8: ("Metagenomics", ("metagenomics", "mgnify")),
    9: ("Software and packages", ("bioconductor", "anaconda")),
}

ENVIRONMENT_VARIABLES: dict[str, tuple[str, ...]] = {
    "ncbi": ("NCBI_EMAIL", "NCBI_API_KEY", "NCBI_TOOL"),
    "publications": ("NCBI_EMAIL",),
    "bioconductor": ("BIOC_VERSION",),
    "sra": ("NCBI_EMAIL", "NCBI_API_KEY"),
    "clinvar": ("NCBI_EMAIL", "NCBI_API_KEY"),
    "biogrid": ("BIOGRID_API_KEY",),
    "disgenet": ("DISGENET_API_KEY",),
    "variation": ("NCBI_EMAIL", "NCBI_API_KEY"),
    "taxonomy": ("NCBI_EMAIL", "NCBI_API_KEY"),
    "phytozome": ("JGI_EMAIL", "JGI_PASSWORD"),
}

PROVIDERS: tuple[str, ...] = tuple(
    provider for _, providers in CATEGORIES.values() for provider in providers)
