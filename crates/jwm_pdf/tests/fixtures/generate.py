"""Regenerate the fixtures using ReportLab, Pillow, pypdf and qpdf."""

from io import BytesIO
from pathlib import Path
import subprocess

from PIL import Image, ImageDraw
from pypdf import PdfReader, PdfWriter
from reportlab.lib.utils import ImageReader
from reportlab.pdfgen.canvas import Canvas


def main():
    output = Path(__file__).parent
    source = BytesIO()
    canvas = Canvas(source, pagesize=(400, 320), invariant=True)
    canvas.setFont("Helvetica", 14)
    canvas.drawString(50, 250, "First page text")
    canvas.drawString(50, 218, "Notes & exact evidence")
    canvas.drawString(50, 186, "Café evidence")
    canvas.drawString(0, 100, "Clipped word")
    canvas.drawString(0, 10, "Outside the crop")
    canvas.showPage()
    canvas.setPageSize((300, 220))
    canvas.setFont("Helvetica", 14)
    canvas.drawString(64, 130, "Rotated evidence")
    canvas.showPage()
    canvas.setPageSize((200, 160))
    scan = Image.new("RGB", (160, 100), "white")
    draw = ImageDraw.Draw(scan)
    draw.rectangle((1, 1, 158, 98), outline="black", width=2)
    draw.text((22, 18), "Scanned notes", fill="black")
    for y in (45, 59, 73):
        draw.rectangle((22, y, 138, y + 2), fill="black")
    canvas.drawImage(ImageReader(scan), 20, 30, width=160, height=100)
    canvas.showPage()
    canvas.save()

    writer = PdfWriter(clone_from=PdfReader(source))
    writer.pages[0].cropbox.lower_left = (20, 30)
    writer.pages[0].cropbox.upper_right = (380, 300)
    writer.pages[1].cropbox.lower_left = (20, 20)
    writer.pages[1].cropbox.upper_right = (280, 200)
    writer.pages[1].rotate(90)
    writer.write(output / "layout.pdf")
    subprocess.run(
        ["qpdf", "--static-id", "--set-page-labels", "1:r", "3:D/7/附录-［",
         "--", output / "layout.pdf", output / "labeled.pdf"],
        check=True,
    )

    protected = PdfWriter()
    protected.add_page(writer.pages[0])
    protected.encrypt("fixture-password")
    protected.write(output / "protected.pdf")


if __name__ == "__main__":
    main()
