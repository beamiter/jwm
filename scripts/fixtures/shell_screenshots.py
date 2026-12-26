"""Screenshot metadata and pixel access for shared shell acceptance runs."""


def screenshot_path(destination, root):
    """Keep in-tree reports portable and resolved external paths usable."""
    return str(destination.relative_to(root) if destination.is_relative_to(root) else destination)


def pixel_data(image):
    """Pillow 12.1 introduced get_flattened_data and deprecated getdata."""
    if hasattr(image, "get_flattened_data"):
        return image.get_flattened_data()
    return image.getdata()
