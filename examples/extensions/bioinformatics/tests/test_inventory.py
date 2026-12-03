"""Offline inventory checks for the complete migrated provider catalog.

The expected provider, tool and resource names below are a static migration
snapshot. They do not import the source project, so these tests keep enforcing
the full surface even after the original repository is gone. Update the
snapshot deliberately when a provider adds, removes or renames a capability.
"""
from __future__ import annotations

import ast
import json
import unittest
from pathlib import Path
from unittest import mock

import httpx

from catalog import CATEGORIES, ENVIRONMENT_VARIABLES, PROVIDERS
from common import http
from registry import MAX_LIMIT, MAX_OFFSET, Registry

PLUGIN_ROOT = Path(__file__).resolve().parents[1]
INITIAL_PROVIDERS = ("pdb", "uniprot", "ncbi")

EXPECTED_TOOLS: dict[str, tuple[str, ...]] = {
    'alliance': (
        'alliance_gene', 'alliance_gene_phenotypes', 'alliance_orthologs', 'alliance_search',
        'alliance_disease_search', 'alliance_alleles',
    ),
    'alphafold': (
        'alphafold_prediction', 'alphafold_batch', 'alphafold_confidence', 'alphafold_model_urls',
    ),
    'anaconda': (
        'anaconda_search', 'anaconda_package', 'anaconda_files',
    ),
    'bgee': (
        'bgee_species', 'bgee_gene_info', 'bgee_gene_species', 'bgee_gene_expression',
        'bgee_gene_expression_scores', 'bgee_anatomy_genes',
    ),
    'bigg': (
        'bigg_models', 'bigg_model', 'bigg_model_reactions', 'bigg_model_metabolites',
        'bigg_reaction', 'bigg_metabolite', 'bigg_search',
    ),
    'bioconductor': (
        'bioconductor_search', 'bioconductor_package', 'bioconductor_install',
    ),
    'biogrid': (
        'biogrid_interactions', 'biogrid_interaction', 'biogrid_evidence', 'biogrid_organisms',
        'biogrid_identifiers', 'biogrid_version',
    ),
    'biostudies': (
        'biostudies_search', 'biostudies_record', 'biostudies_files', 'biostudies_samples',
    ),
    'bvbrc': (
        'bvbrc_genome_search', 'bvbrc_genome', 'bvbrc_features',
    ),
    'cbioportal': (
        'cbioportal_studies', 'cbioportal_samples', 'cbioportal_clinical', 'cbioportal_molecular_profiles',
        'cbioportal_mutations', 'cbioportal_molecular_data',
    ),
    'chembl': (
        'chembl_search', 'chembl_molecule', 'chembl_target', 'chembl_activities',
        'chembl_assay', 'chembl_mechanisms',
    ),
    'civic': (
        'civic_search', 'civic_gene', 'civic_gene_variants', 'civic_variant',
        'civic_evidence_item', 'civic_variant_evidence',
    ),
    'clinicaltrials': (
        'trial_search', 'trial_study',
    ),
    'clinvar': (
        'clinvar_search', 'clinvar_variant', 'clinvar_variants', 'clinvar_rcv',
    ),
    'cncb': (
        'cncb_genome', 'cncb_assembly', 'cncb_bioproject', 'cncb_biosample',
        'cncb_genbase_fasta', 'cncb_icg_record', 'cncb_search', 'cncb_database_catalog',
    ),
    'complexportal': (
        'complexportal_search', 'complexportal_details', 'complexportal_participants',
    ),
    'datasets': (
        'dataset_assemblies', 'dataset_assembly', 'dataset_genes', 'dataset_taxon',
    ),
    'depmap': (
        'depmap_datasets', 'depmap_cell_line_sensitivity', 'depmap_cell_line_datasets', 'depmap_gene_characterization',
        'depmap_compound_availability', 'depmap_compound_drc_dataset', 'depmap_compound_summary', 'depmap_compound_dose_curves',
    ),
    'dgidb': (
        'dgidb_genes', 'dgidb_drugs', 'dgidb_gene_matches',
    ),
    'disgenet': (
        'disgenet_gda_summary', 'disgenet_gene_diseases', 'disgenet_disease_genes', 'disgenet_vda_summary',
        'disgenet_variant_diseases', 'disgenet_disease_variants',
    ),
    'emdb': (
        'emdb_entry', 'emdb_resolution', 'emdb_map_files', 'emdb_search',
    ),
    'ena': (
        'ena_search', 'ena_record', 'ena_fastq', 'ena_fields',
    ),
    'encode': (
        'encode_search', 'encode_experiment', 'encode_files', 'encode_biosamples',
        'encode_target',
    ),
    'enrichr': (
        'enrichr_libraries', 'enrichr_submit_genes', 'enrichr_enrich',
    ),
    'ensembl': (
        'ensembl_lookup', 'ensembl_lookup_symbol', 'ensembl_xrefs', 'ensembl_overlap',
        'ensembl_species', 'ensembl_lookup_batch', 'ensembl_sequence', 'ensembl_homologs',
        'ensembl_variation', 'ensembl_region_variants',
    ),
    'expressionatlas': (
        'atlas_experiments', 'atlas_experiment',
    ),
    'gdc': (
        'gdc_projects', 'gdc_cases', 'gdc_files', 'gdc_file',
        'gdc_manifest', 'gdc_download_url',
    ),
    'gnomad': (
        'gnomad_variant', 'gnomad_gene', 'gnomad_gene_search',
    ),
    'gprofiler': (
        'gprofiler_enrichment', 'gprofiler_convert', 'gprofiler_orthologs',
    ),
    'gtex': (
        'gtex_service_info', 'gtex_tissue_list', 'gtex_gene_search', 'gtex_median_gene_expression',
        'gtex_gene_expression', 'gtex_eqtl',
    ),
    'gwas': (
        'gwas_traits', 'gwas_studies', 'gwas_study', 'gwas_associations',
        'gwas_variant',
    ),
    'hgnc': (
        'hgnc_entry', 'hgnc_symbol', 'hgnc_search', 'hgnc_aliases',
    ),
    'hpa': (
        'hpa_search', 'hpa_gene', 'hpa_tissue_expression', 'hpa_cell_expression',
        'hpa_subcellular_location', 'hpa_pathology',
    ),
    'hpo': (
        'hpo_search', 'hpo_term', 'hpo_terms', 'hpo_children',
        'hpo_parents', 'hpo_ancestors', 'hpo_descendants',
    ),
    'intact': (
        'intact_interaction_search', 'intact_interactor_search', 'intact_interaction_details', 'intact_publication_interactions',
    ),
    'interpro': (
        'interpro_search', 'interpro_entry', 'interpro_protein_annotations', 'interpro_proteins',
    ),
    'jaspar': (
        'jaspar_search', 'jaspar_matrix',
    ),
    'kegg': (
        'kegg_list', 'kegg_find', 'kegg_get', 'kegg_link',
        'kegg_conv',
    ),
    'mesh': (
        'mesh_lookup', 'mesh_entry', 'mesh_tree',
    ),
    'metabolights': (
        'metabolights_studies', 'metabolights_study', 'metabolights_study_files', 'metabolights_study_assays',
    ),
    'metagenomics': (
        'mgrast_projects', 'mgrast_project', 'mgrast_metagenome', 'mgrast_sample',
        'mgrast_annotation',
    ),
    'mgnify': (
        'mgnify_studies', 'mgnify_study', 'mgnify_analyses', 'mgnify_biome',
    ),
    'mondo': (
        'mondo_search', 'mondo_entry', 'mondo_xrefs', 'mondo_xref_lookup',
        'mondo_children',
    ),
    'msigdb': (
        'msigdb_gene_set', 'msigdb_gene_set_genes', 'msigdb_gene_sets', 'msigdb_collections',
    ),
    'mygene': (
        'mygene_query', 'mygene_gene', 'mygene_batch', 'myvariant_variant',
        'myvariant_batch', 'mygene_metadata',
    ),
    'ncbi': (
        'ncbi_search', 'ncbi_summary', 'ncbi_fetch', 'ncbi_link',
        'pubmed_search', 'pubmed_citations', 'sra_search', 'sra_files',
        'find_data', 'geo_search', 'geo_record', 'geo_files',
        'download_plan', 'geo_metadata', 'blast_submit', 'blast_status',
        'blast_results',
    ),
    'ols': (
        'ols_search', 'ols_ontologies', 'ols_term', 'ols_ancestors',
        'ols_children',
    ),
    'omnipath': (
        'omnipath_interactions', 'omnipath_enzyme_substrate', 'omnipath_complexes', 'omnipath_annotations',
    ),
    'opentargets': (
        'opentargets_search', 'opentargets_target', 'opentargets_disease', 'opentargets_associations',
        'opentargets_drug', 'opentargets_evidence',
    ),
    'opentree': (
        'opentree_match_names', 'opentree_node', 'opentree_about',
    ),
    'panelapp': (
        'panelapp_panels', 'panelapp_panel', 'panelapp_panel_genes', 'panelapp_gene',
    ),
    'panglao': (
        'panglao_cell_types', 'panglao_cell_type_markers', 'panglao_gene_markers', 'panglao_markers_by_organ',
        'panglao_search_markers',
    ),
    'pdb': (
        'pdb_search', 'pdb_entry', 'pdb_download_url',
    ),
    'pdbe': (
        'pdbe_entry_summary', 'pdbe_sifts_uniprot', 'pdbe_sifts_ena', 'pdbe_pdbe_kb_summary',
        'pdbe_ligands', 'pdbe_modified_residues', 'pdbe_secondary_structure',
    ),
    'pharmgkb': (
        'pharmgkb_drug', 'pharmgkb_gene', 'pharmgkb_variant', 'pharmgkb_search',
        'pharmgkb_clinical_annotations', 'pharmgkb_annotations',
    ),
    'phytozome': (
        'phytozome_organisms', 'phytozome_organism', 'phytozome_gene', 'phytozome_gene_search',
        'phytozome_download_info',
    ),
    'pride': (
        'pride_search_projects', 'pride_project',
    ),
    'pubchem': (
        'pubchem_resolve', 'pubchem_compound', 'pubchem_synonyms', 'pubchem_description',
        'pubchem_substance', 'pubchem_aid', 'pubchem_annotation',
    ),
    'publications': (
        'publication_search', 'publication_by_doi', 'publication_related', 'publication_europepmc',
    ),
    'quickgo': (
        'quickgo_go_term', 'quickgo_go_search', 'quickgo_annotations', 'quickgo_slim',
    ),
    'reactome': (
        'reactome_search', 'reactome_entry', 'reactome_pathway_events', 'reactome_participants',
        'reactome_pathways_for_gene',
    ),
    'rnacentral': (
        'rnacentral_search', 'rnacentral_entry', 'rnacentral_sequence', 'rnacentral_publications',
    ),
    'rxnorm': (
        'rxnorm_drugs', 'rxnorm_properties', 'rxnorm_related',
    ),
    'singlecell': (
        'hca_search', 'hca_project', 'scp_search_studies', 'scp_study_annotations',
        'scp_study_annotation', 'scp_study_clusters', 'scp_study_files_summary',
    ),
    'sra': (
        'sra_search', 'sra_run_metadata', 'sra_studies',
    ),
    'stitch': (
        'stitch_resolve', 'stitch_interactions', 'stitch_enrichment',
    ),
    'string': (
        'string_resolve', 'string_interactions', 'string_enrichment',
    ),
    'taxonomy': (
        'taxon_lookup', 'taxon_search', 'taxon_children', 'taxon_gbif_match',
        'taxon_gbif_species',
    ),
    'ucsc': (
        'ucsc_list_genomes', 'ucsc_list_tracks', 'ucsc_list_chromosomes', 'ucsc_get_data',
        'ucsc_search_genomes',
    ),
    'unichem': (
        'unichem_sources', 'unichem_source', 'unichem_resolve', 'unichem_cross_references',
    ),
    'uniprot': (
        'uniprot_search', 'uniprot_entry', 'uniprot_function', 'uniprot_sequence',
        'uniprot_mapping_submit', 'uniprot_mapping_status', 'uniprot_mapping_results',
    ),
    'variation': (
        'variation_entry', 'variation_populations', 'variation_batch', 'dbsnp_summary',
        'dbsnp_search',
    ),
    'vep': (
        'vep_hgvs', 'vep_hgvs_batch', 'vep_region', 'vep_region_batch',
        'vep_id', 'vep_id_batch',
    ),
    'wikipathways': (
        'wikipathways_organisms', 'wikipathways_search', 'wikipathways_species_pathways',
    ),
}

EXPECTED_RESOURCES: dict[str, tuple[str, ...]] = {
    'alliance': ('alliance://member_databases',),
    'alphafold': ('alphafold://capabilities',),
    'anaconda': ('anaconda://endpoints',),
    'bgee': ('bgee://sparql',),
    'bigg': ('bigg://search-types',),
    'bioconductor': ('bioconductor://repositories',),
    'biogrid': ('biogrid://endpoints',),
    'biostudies': ('biostudies://collections',),
    'bvbrc': (),
    'cbioportal': ('cbioportal://constraints',),
    'chembl': ('chembl://resources',),
    'civic': ('civic://entities',),
    'clinicaltrials': ('clinicaltrials://statuses',),
    'clinvar': ('clinvar://constraints',),
    'cncb': ('cncb://databases',),
    'complexportal': ('complexportal://endpoints',),
    'datasets': ('datasets://reports',),
    'depmap': ('depmap://endpoints',),
    'dgidb': (),
    'disgenet': ('disgenet://sources',),
    'emdb': ('emdb://search-fields',),
    'ena': ('ena://results',),
    'encode': ('encode://statuses',),
    'enrichr': (),
    'ensembl': ('ensembl://features',),
    'expressionatlas': ('expressionatlas://catalogue',),
    'gdc': ('gdc://projects',),
    'gnomad': (),
    'gprofiler': ('gprofiler://sources',),
    'gtex': ('gtex://datasets',),
    'gwas': ('gwas://endpoints',),
    'hgnc': ('hgnc://fields',),
    'hpa': ('hpa://fields',),
    'hpo': ('hpo://constraints',),
    'intact': ('intact://search-endpoints',),
    'interpro': ('interpro://databases',),
    'jaspar': (),
    'kegg': ('kegg://databases',),
    'mesh': ('mesh://scopes',),
    'metabolights': (),
    'metagenomics': ('metagenomics://sources',),
    'mgnify': (),
    'mondo': ('mondo://release',),
    'msigdb': ('msigdb://collections',),
    'mygene': ('mygene://services',),
    'ncbi': ('ncbi://databases', 'ncbi://blast'),
    'ols': (),
    'omnipath': (),
    'opentargets': ('opentargets://enums',),
    'opentree': (),
    'panelapp': (),
    'panglao': ('panglao://species',),
    'pdb': ('pdb://search-scopes',),
    'pdbe': ('pdbe://endpoints',),
    'pharmgkb': ('pharmgkb://enums',),
    'phytozome': ('phytozome://endpoints',),
    'pride': (),
    'pubchem': ('pubchem://databases',),
    'publications': ('publications://publishers',),
    'quickgo': ('quickgo://controlled-values',),
    'reactome': ('reactome://mapping-resources',),
    'rnacentral': (),
    'rxnorm': (),
    'singlecell': ('singlecell://entities',),
    'sra': ('sra://endpoints',),
    'stitch': ('stitch://constraints',),
    'string': ('string://constraints',),
    'taxonomy': ('taxonomy://databases',),
    'ucsc': ('ucsc://endpoints',),
    'unichem': (),
    'uniprot': ('uniprot://databases',),
    'variation': ('variation://sources',),
    'vep': ('vep://parameters',),
    'wikipathways': (),
}

EXPECTED_MUTATING = frozenset({
    ('enrichr', 'enrichr_submit_genes'),
    ('ncbi', 'blast_submit'),
    ('uniprot', 'uniprot_mapping_submit'),
})

INITIAL_TOOLS = frozenset(
    (provider, tool) for provider in INITIAL_PROVIDERS for tool in EXPECTED_TOOLS[provider])


def all_pages(instance: Registry | None = None) -> tuple[int, list[dict]]:
    """Walk the registry with public offset pagination and return every row."""
    instance = Registry() if instance is None else instance
    rows: list[dict] = []
    offset = 0
    total: int | None = None
    while True:
        result = instance.search(limit=MAX_LIMIT, offset=offset)
        if total is None:
            total = result["total"]
        else:
            assert result["total"] == total, "total changed between pages"
        assert result["offset"] == offset
        rows.extend(result["results"])
        if not result["truncated"]:
            break
        offset = result["offset"] + len(result["results"])
        assert offset <= total, "truncated page did not advance within total"
    return total or 0, rows


def grouped(rows: list[dict]) -> dict[str, list[str]]:
    tools: dict[str, list[str]] = {provider: [] for provider in EXPECTED_TOOLS}
    for row in rows:
        tools[row["provider"]].append(row["name"])
    return tools


def keyed(rows: list[dict]) -> dict[tuple[str, str], dict]:
    return {(row["provider"], row["name"]): row for row in rows}


class CatalogTests(unittest.TestCase):
    def test_catalog_declares_the_expected_providers_once(self):
        flattened = tuple(provider for _, providers in CATEGORIES.values()
                          for provider in providers)
        self.assertEqual(PROVIDERS, flattened)
        self.assertEqual(len(PROVIDERS), 74)
        self.assertEqual(len(set(PROVIDERS)), 74)
        self.assertEqual(set(PROVIDERS), set(EXPECTED_TOOLS))

    def test_categories_are_nonempty_named_and_ordered(self):
        self.assertEqual(list(CATEGORIES), list(range(1, len(CATEGORIES) + 1)))
        for number, (name, providers) in CATEGORIES.items():
            with self.subTest(category=number):
                self.assertIsInstance(name, str)
                self.assertTrue(name)
                self.assertTrue(providers)
                self.assertEqual(len(providers), len(set(providers)))

    def test_environment_variables_name_known_providers(self):
        self.assertLessEqual(set(ENVIRONMENT_VARIABLES), set(PROVIDERS))
        for provider, names in ENVIRONMENT_VARIABLES.items():
            with self.subTest(provider=provider):
                self.assertIsInstance(names, tuple)
                self.assertTrue(names)
                self.assertEqual(len(names), len(set(names)))


class InventoryTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        instance = Registry()
        missing: list[str] = []
        for provider in PROVIDERS:
            try:
                instance.search(provider=provider, offset=MAX_OFFSET)
            except ModuleNotFoundError:
                missing.append(provider)
        if missing:
            raise AssertionError(
                "provider modules are not migrated yet: " + ", ".join(missing))
        cls.registry = instance
        cls.total, cls.rows = all_pages(instance)

    def test_inventory_has_every_expected_tool_in_order(self):
        self.assertEqual(self.total, 357)
        self.assertEqual(len(self.rows), 357)
        self.assertEqual(len(keyed(self.rows)), 357)
        tools = grouped(self.rows)
        self.assertEqual(set(tools), set(EXPECTED_TOOLS))
        for provider, expected in EXPECTED_TOOLS.items():
            with self.subTest(provider=provider):
                self.assertEqual(tuple(tools[provider]), expected)

    def test_inventory_has_every_expected_resource_once_per_provider(self):
        resources = 0
        for provider, expected in EXPECTED_RESOURCES.items():
            with self.subTest(provider=provider):
                result = self.registry.search(provider=provider, offset=MAX_OFFSET)
                self.assertEqual(result["results"], [])
                self.assertEqual(tuple(entry["uri"] for entry in result["resources"]),
                                 expected)
                for entry in result["resources"]:
                    self.assertEqual(entry["provider"], provider)
                    self.assertIsInstance(entry["content"], (str, dict))
                resources += len(result["resources"])
        self.assertEqual(resources, 59)
        for row in self.rows:
            with self.subTest(provider=row["provider"], tool=row["name"]):
                self.assertEqual(tuple(row["resource_uris"]),
                                 EXPECTED_RESOURCES[row["provider"]])

    def test_initial_provider_slice_and_duplicate_sra_search_are_present(self):
        self.assertEqual(len(INITIAL_TOOLS), 27)
        rows = keyed(self.rows)
        self.assertLessEqual(INITIAL_TOOLS, set(rows))
        for key in (("ncbi", "sra_search"), ("sra", "sra_search")):
            self.assertIn(key, rows)
        self.assertNotEqual(rows[("ncbi", "sra_search")]["description"],
                            rows[("sra", "sra_search")]["description"])

    def test_mutating_tools_match_the_expected_declarations(self):
        mutating = {(row["provider"], row["name"]) for row in self.rows if row["mutating"]}
        self.assertEqual(mutating, EXPECTED_MUTATING)

    def test_pagination_reports_offset_total_and_accurate_truncation(self):
        first = self.registry.search(limit=10)
        second = self.registry.search(limit=10, offset=10)
        self.assertEqual(first["offset"], 0)
        self.assertEqual(second["offset"], 10)
        self.assertEqual(first["total"], self.total)
        self.assertEqual(second["total"], self.total)
        self.assertEqual(first["results"] + second["results"], self.rows[:20])
        self.assertTrue(first["truncated"])
        last = self.registry.search(limit=10, offset=self.total - 10)
        self.assertFalse(last["truncated"])
        beyond = self.registry.search(limit=10, offset=self.total)
        self.assertEqual(beyond["results"], [])
        self.assertFalse(beyond["truncated"])

    def test_schemas_are_self_contained_and_preserve_annotations(self):
        for row in self.rows:
            schema = row["parameters"]
            with self.subTest(provider=row["provider"], tool=row["name"]):
                self.assertEqual(schema["type"], "object")
                self.assertFalse(schema["additionalProperties"])
                self.assertIsInstance(schema["properties"], dict)
                self.assertIsInstance(schema.get("required", []), list)
                self.assertLessEqual(set(schema.get("required", [])), set(schema["properties"]))
                serialized = str(schema)
                self.assertNotIn("$defs", serialized)
                self.assertNotIn("$ref", serialized)
                for name, property_schema in schema["properties"].items():
                    if name not in schema.get("required", []):
                        self.assertIn("default", property_schema,
                                      f"{name} has no default and is not required")
                self.assertTrue(row["description"].strip())

    def test_schema_and_resources_do_not_touch_the_network(self):
        guard = AssertionError("inventory attempted network access")
        with mock.patch.object(http, "_shared_client", side_effect=guard), \
                mock.patch.object(httpx.AsyncClient, "__init__", side_effect=guard), \
                mock.patch.object(httpx.Client, "__init__", side_effect=guard):
            total, rows = all_pages(Registry())
            self.assertEqual(total, 357)
            self.assertEqual(len(rows), 357)
            for provider in PROVIDERS:
                result = Registry().search(provider=provider, offset=MAX_OFFSET)
                self.assertIsInstance(result["resources"], list)

    def test_default_search_fits_the_runtime_result_budget(self):
        for query in ("", "search", "gene"):
            with self.subTest(query=query):
                content = json.dumps(self.registry.search(query=query),
                                     ensure_ascii=False, indent=2)
                self.assertLess(len(content.encode("utf-8")), 48_000)

    def test_runtime_and_providers_do_not_depend_on_an_mcp_sdk(self):
        paths = [PLUGIN_ROOT / name for name in
                 ("main.py", "runtime.py", "registry.py", "catalog.py")]
        for directory in ("providers", "common"):
            paths.extend(sorted((PLUGIN_ROOT / directory).glob("*.py")))
        for path in paths:
            tree = ast.parse(path.read_text(encoding="utf-8"), filename=str(path))
            for node in ast.walk(tree):
                modules: list[str] = []
                if isinstance(node, ast.Import):
                    modules = [alias.name for alias in node.names]
                elif isinstance(node, ast.ImportFrom) and node.module:
                    modules = [node.module]
                for module in modules:
                    root = module.split(".", 1)[0]
                    with self.subTest(path=path.name, module=module):
                        self.assertNotEqual(root, "mcp")
                        self.assertNotEqual(root, "bioinformatics_mcp")
        requirements = (PLUGIN_ROOT / "requirements.txt").read_text(encoding="utf-8")
        self.assertNotIn("mcp", requirements.casefold())


if __name__ == "__main__":
    unittest.main()
