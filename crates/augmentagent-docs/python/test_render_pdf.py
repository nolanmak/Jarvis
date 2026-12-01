import os
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from render_pdf import DOC_FONTS, FALLBACK_FONT_DIRS, font_dir, font_dirs, render_pdf


def extracted(pdf):
    return subprocess.run(['pdftotext', '-', '-'], input=pdf, capture_output=True, check=True).stdout.decode()


def stub_fonts(directory, count):
    for _, file in DOC_FONTS[:count]:
        (Path(directory) / file).write_bytes(b'stub')
    return directory


class RenderPdfTests(unittest.TestCase):
    def test_document_formatting_and_unicode(self):
        pdf = render_pdf('# Lawyer packet\n\nCafé — “quoted” & <literal>.\n\n## Evidence\n\n- First **important** item\n- Second item\n\n1. Ordered step\n2. Next step\n\n| Date | Event |\n| --- | --- |\n| September | Inspection |\n\n```text\ncode <sample>\n```\n\n[Source](https://example.com/source)')
        self.assertTrue(pdf.startswith(b'%PDF-'))
        text = extracted(pdf)
        for expected in ['Lawyer packet', 'Café', 'quoted', 'Evidence', 'important', 'Ordered step', 'September', 'Inspection', 'code <sample>', 'https://example.com/source']:
            self.assertIn(expected, text)

    def test_long_document_paginates_without_losing_tail(self):
        text = extracted(render_pdf('# Long report\n\n' + '\n\n'.join(f'Paragraph {i}: ' + 'Evidence and detail. ' * 40 for i in range(80)) + '\n\nEND OF REPORT'))
        self.assertGreater(text.count('\f'), 2)
        self.assertIn('END OF REPORT', text)

    def test_images_and_raw_html_never_load_resources(self):
        with patch('urllib.request.urlopen', side_effect=AssertionError('no network')):
            text = extracted(render_pdf('![Evidence photo](file:///etc/passwd)\n\n<img src="https://example.com/private.png">\n\n<script>alert(1)</script>'))
        self.assertIn('Evidence photo', text)
        self.assertNotIn('root:x:', text)

    def test_long_table_splits_across_pages(self):
        md = '| Item | Notes |\n| --- | --- |\n' + '\n'.join(f'| Row {i} | ' + 'Detail ' * 20 + ' |' for i in range(150))
        text = extracted(render_pdf(md))
        self.assertIn('Row 149', text)
        self.assertGreater(text.count('\f'), 2)

    def test_table_row_taller_than_a_page_keeps_all_text(self):
        md = '| Evidence |\n| --- |\n| ' + ' '.join(f'Detail{i}.' for i in range(2500)) + ' FinalCell |'
        text = extracted(render_pdf(md))
        self.assertGreater(text.count('\f'), 2)
        for expected in ['Detail0.', 'Detail1250.', 'Detail2499.', 'FinalCell']:
            self.assertIn(expected, text)

    def test_table_header_taller_than_a_page_keeps_all_text(self):
        md = '| ' + ' '.join(f'Heading{i}.' for i in range(2500)) + ' FinalHeading |\n| --- |\n| Evidence row |'
        text = extracted(render_pdf(md))
        for expected in ['Heading0.', 'Heading2499.', 'FinalHeading', 'Evidence row']:
            self.assertIn(expected, text)

    def test_numbered_list_preserves_starting_number(self):
        text = extracted(render_pdf('7. Seventh exhibit\n8. Eighth exhibit'))
        self.assertIn('7. Seventh exhibit', text)
        self.assertIn('8. Eighth exhibit', text)

    def test_empty_document_is_rejected(self):
        with self.assertRaisesRegex(ValueError, 'empty'):
            render_pdf('  \n')


class FontDiscoveryTests(unittest.TestCase):
    def test_env_dir_with_all_four_fonts_wins(self):
        with tempfile.TemporaryDirectory() as directory:
            stub_fonts(directory, 4)
            with patch.dict(os.environ, {'AUGMENTAGENT_PDF_FONT_DIR': directory}):
                self.assertEqual(font_dir(), Path(directory))

    def test_incomplete_dir_is_skipped_and_error_is_unchanged(self):
        with tempfile.TemporaryDirectory() as directory:
            stub_fonts(directory, 3)
            with patch.dict(os.environ, {'AUGMENTAGENT_PDF_FONT_DIR': directory}), \
                    patch('render_pdf.FALLBACK_FONT_DIRS', ()):
                with self.assertRaises(RuntimeError) as failure:
                    render_pdf('# Exhibit list\n\nFirst exhibit')
            self.assertEqual(str(failure.exception), 'PDF fonts missing: install fonts-liberation')

    def test_incomplete_dir_never_hides_a_later_complete_one(self):
        with tempfile.TemporaryDirectory() as partial, tempfile.TemporaryDirectory() as complete:
            stub_fonts(partial, 3)
            stub_fonts(complete, 4)
            with patch.dict(os.environ, {'AUGMENTAGENT_PDF_FONT_DIR': partial}), \
                    patch('render_pdf.FALLBACK_FONT_DIRS', (complete,)):
                self.assertEqual(font_dir(), Path(complete))

    def test_candidates_keep_the_documented_order_and_expand_home(self):
        with patch.dict(os.environ, {'AUGMENTAGENT_PDF_FONT_DIR': '/configured', 'HOME': '/home/example'}):
            self.assertEqual(font_dirs(), [Path('/configured'), Path('/usr/share/fonts/truetype/liberation'),
                                           Path('/home/example/Library/Fonts'), Path('/Library/Fonts'),
                                           Path('/opt/homebrew/share/fonts'), Path('/usr/local/share/fonts')])

    def test_unset_env_dir_is_not_a_candidate(self):
        with patch.dict(os.environ):
            os.environ.pop('AUGMENTAGENT_PDF_FONT_DIR', None)
            self.assertEqual(font_dirs(), [Path(name).expanduser() for name in FALLBACK_FONT_DIRS])


if __name__ == '__main__':
    unittest.main()
