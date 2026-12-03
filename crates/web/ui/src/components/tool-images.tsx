import { toolImageUrl, type ToolImage } from "@/lib/chat";

/** Images a tool attached, numbered from `first` within the call's result. */
export function ToolImages({ images, first = 0 }: { images: ToolImage[]; first?: number }) {
  if (!images.length) return null;
  return (
    <div className="tool-images">
      {images.map((image, offset) => {
        const index = first + offset;
        const url = toolImageUrl(image);
        return url ? (
          <figure key={index}>
            <img src={url} alt={`Tool output image ${index + 1}`} loading="lazy" />
            <a
              href={url}
              download={`tool-output-${index + 1}.${image.mediaType === "image/jpeg" ? "jpg" : image.mediaType.slice(6)}`}
            >
              Download image {index + 1}
            </a>
          </figure>
        ) : (
          <p key={index}>Unsupported or invalid tool image</p>
        );
      })}
    </div>
  );
}
